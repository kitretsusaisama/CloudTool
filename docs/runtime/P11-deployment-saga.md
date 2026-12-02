# P11.13–P11.20 — Remote Deployment Saga

**Snapshot:** Sovereign Slice 14, 2026-11-21  
**Status:** Durable intent/state-machine slice implemented; live remote deployment and production promotion deliberately disabled.

## Executive boundary

This increment adds a durable, immutable, fenced record of remote deployment intent and its observed lifecycle. It does **not** claim to deploy a remote workload end to end.

The current `ProxyPort` accepts a loopback upstream (`127.0.0.1:<port>`). A workload placed on another host cannot be safely promoted through that interface. Reusing the local route would direct traffic to the control-plane machine, not the remote host. For that reason:

- `deploy.remote` persists a deployment record and a secret-free saga intent, then transitions the saga to `needs_operator` before any agent-side effect.
- The handler does not enqueue a `deploy.remote` agent command.
- `rollback.remote` remains fail-closed.
- `health_verified -> promotion_prepared`, `promotion_prepared -> promoted`, and `promoted -> committed` are not enabled by the domain transition graph or SQLite transition trigger.
- A numeric proxy generation is not accepted as proof of safe remote routing. A future implementation needs a receipt bound to an authenticated, policy-validated remote upstream and the exact deployment identity.

This is an intentional safety hold, not a successful deployment implementation.

## P11.13 — Durable deployment intent

Migration `0050_remote_deployment_saga.sql` creates `remote_deployment_saga` and its append-only event table. Creation is atomic with the generation-1 event. The actual caller fencing token is stored in both records; it is not replaced by a hard-coded initial token.

The typed `RemoteDeploySpec` is versioned and canonicalized. It carries app, deployment and server identity, the creation fence, requested image reference, application port, health path/timeout, and the supported `bluegreen` strategy. The spec is immutable after creation and its SHA-256 is checked against canonical bytes.

The database rejects secret/environment/ciphertext/credential fields and mount/bind/volume fields. This schema is deliberately not a secret transport or filesystem authorization mechanism.

## P11.14 — Artifact identity boundary

The saga distinguishes the operator-requested image reference from `pinned_image_ref`. Entering `image_pulled` requires an immutable `@sha256:<64 lowercase hex>` reference.

The digest check is a state-integrity gate only. This increment does not resolve mutable tags through a trusted registry, verify signatures/provenance, transfer artifacts to an agent, or prove that the runtime pulled the exact bytes. Those capabilities remain blockers; the saga is not advanced to `image_pulled` by the current handler.

## P11.15 — Container creation evidence

The state machine reserves `container_created` for a recorded runtime container identity and a bounded published host port. The canonical container name is derived from app/deployment UUIDs. The database refuses the state transition without both fields.

No deployment container is currently created by `RemoteDeployHandler`. The remote agent's existing safe executor supports inspect/log/stop only. A future creator must use an idempotent create identity and reconcile an ambiguous create response by inspecting that exact canonical identity before retrying.

## P11.16 — Health evidence

`health_verified` requires a bounded, exact evidence object:

- `ok: true`
- `latency_ms` in `[0,120000]`
- `health_path` exactly equal to the immutable spec path
- positive `checked_at_unix`
- no extra or missing fields

This proves only that a declared probe was reported successful by a future trusted verifier. The present deployment handler does not fabricate this evidence or promote an application based on container liveness.

## P11.17 — Traffic promotion

Remote promotion is blocked. Current `ProxyPort` supports loopback upstreams only, so there is no safe remote upstream binding. Future promotion needs at minimum:

1. A remote upstream descriptor containing authenticated server identity, exact deployment identity, address/port, and policy-approved transport.
2. Control-plane validation that the host and workload still match the current deployment fence.
3. A proxy prepare/commit operation with atomic generation CAS.
4. A receipt containing the exact upstream identity, route generation, and committed proxy state.
5. Readback proving the active route matches that receipt.
6. A race test proving the previous route remains active when validation or commit fails.

Until those exist, neither `promotion_prepared`, `promoted`, nor `committed` can be reached through the supported transition graph. A generation integer on its own is not a proxy receipt.

## P11.18 — Compensation evidence

The saga supports an explicit `compensating` state. Reaching `compensated` requires evidence matching one of two exact forms:

- No external effect was initiated before image pull: `{"no_effect":true}`.
- An image was pulled but no container was created: the exact pinned image reference plus `image_retained:true` and `workload_absent:true`. A pull is an external effect and cannot be mislabeled as `no_effect`; retaining the image is explicitly recorded as cache state.
- A container was created: exact container ID plus `stopped:true`, `removed:true`, and `observed_absent:true`.

Unknown evidence keys, mismatched container/image identities, missing proof, numeric substitutes for JSON booleans, and arbitrary log/error strings are rejected. The evidence is not a substitute for performing compensation: no deployment executor currently produces it. Rollback therefore remains disabled rather than falsely marking a resource compensated.

## P11.19 — Crash recovery

A bounded recovery job scans at most 500 nonterminal sagas. Records older than 120 seconds are advanced to `needs_operator` with the low-cardinality reason `ambiguous_effect_requires_operator`, using generation CAS and the saga's existing monotonic fence.

This is a conservative ambiguity park. It is **not** automatic observation, retry, rollback, or compensation. The recovery job does not know whether an external image pull, create, start, or health probe happened because no complete remote effect executor and authoritative observation contract exists. Blind replay could duplicate a resource or interrupt a serving deployment.

A future recovery loop must inspect the exact host/container identity, use the current host boot and agent-session fence, reconcile observed effect against the saga generation, and only then choose a retry, forward action, compensation, or operator hold.

## P11.20 — Acceptance and evidence

### Checks executed in this environment

- P09 source invariants: 49.
- P10 source invariants: 51.
- P10 SQLite exercises: passed.
- P11 source invariants: 105.
- P11 SQLite fleet/session exercises: passed.
- P11 deployment-saga SQLite failure-boundary exercises: passed.
- All repository SQLite migrations applied in order to an in-memory SQLite database: passed (43 migration files).
- Python syntax and shell syntax checks: passed.
- Final archive ZIP integrity: must be rechecked after packaging.

These checks do not compile or execute Rust. Cargo, rustc and rustfmt are unavailable in the current environment; Rust formatting, compilation, unit/integration tests and Clippy remain unverified.

### Required Linux G3 matrix — not run

| ID | Fault / race | Required assertion |
|---|---|---|
| G3-01 | Duplicate submit for same durable job | One deployment identity and one saga; no duplicate external effect |
| G3-02 | Mutable image tag changes during resolution | Runtime runs only the recorded immutable digest |
| G3-03 | Agent dies after image pull response is lost | Recovery inspects exact host and artifact state before retry |
| G3-04 | Container create response is lost | Inspect canonical name; never create a second container blindly |
| G3-05 | Start response is lost | Read back exact container state before any repeat start |
| G3-06 | Health endpoint wrong path, timeout, non-success | No health proof; no promotion |
| G3-07 | Remote proxy route rejected or host identity changes | Existing route remains active; saga does not promote |
| G3-08 | Compensation races with agent/session takeover | Exact container stop/remove/absence proof under current fence |
| G3-09 | Partition during poll/ack and job lease renewal | Same command identity; ambiguous effects inspected, never blindly replayed |
| G3-10 | Host reboot during create/start | Host boot identity invalidates stale process/container assumptions |
| G3-11 | Recovery job overlaps saga advancement | Generation CAS allows one transition; stale scan cannot overwrite successor |
| G3-12 | Two agents claim the same host or cloned credentials | One current session epoch; stale agent cannot mutate control-plane state |
| G3-13 | Promotion commit races with a newer deployment | Proxy receipt/upstream fence binds only the winning deployment |
| G3-14 | Control-plane process crashes between saga update and event insert | One DB transaction commits both or neither |
| G3-15 | Disk-full / SQLite busy during state advancement | No partially committed phase/event; retry is safe |
| G3-16 | Decommission during in-flight deployment | Drain/decommission refuses until commands and effects are settled |

**G3 is not passed.** It requires a disposable multi-host Linux environment, the pinned Rust toolchain, the real agent, runtime and proxy adapters, and injected process/network/storage faults.

## Phase assessment

| Subphase | Assessment |
|---|---|
| P11.13 | Durable intent, immutable spec, fenced append-only saga: implemented |
| P11.14 | Digest pin contract and secret-free artifact boundary: modeled; registry resolution/transfer not implemented |
| P11.15 | Create identity and evidence gate: modeled; runtime create adapter not implemented |
| P11.16 | Exact health evidence contract: modeled; remote probe executor not implemented |
| P11.17 | Remote upstream promotion: blocked by loopback-only proxy contract |
| P11.18 | Compensation evidence contract: implemented; actual compensation executor not implemented |
| P11.19 | Bounded stale-saga parking: implemented; automatic effect reconciliation not implemented |
| P11.20 | SQL/source acceptance checks: implemented; Rust and G3 acceptance not run |

## Decision

**P11.13–P11.20 has an integrated durable-saga foundation, not a production remote deployment system.** Keep `deploy.remote` and `rollback.remote` disabled. The next implementation dependency is the authenticated remote-upstream `ProxyPort` contract plus a typed idempotent deployment executor and authoritative observation interface. Only after those contracts exist should the remaining transitions be enabled.
