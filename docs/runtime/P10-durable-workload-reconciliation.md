# P10 — Durable workload ownership and reconciliation

## Scope of this increment

P10 starts by making desired workload state durable before any kernel side effect. Migration `0043_runtime_workload.sql` introduces `runtime_workload`, the authority for workload identity, tenant/app/deployment ownership, desired state, observed state, immutable specification bytes and SHA-256 digest, stable cgroup name, host assignment, generation, runtime observation, and a bounded reconciliation lease.

The SQLite adapter exposes:

- `create_runtime_workload`: inserts generation 1 / observed `unknown` before cgroup creation. Workload IDs and owner IDs must be non-nil; the cgroup name must be exactly `workload-<UUID-simple>` (the 32 hexadecimal digits without hyphens; matching P09 cgroup creation); JSON must parse; the supplied digest must match the exact spec bytes.
- `set_runtime_desired_state`: compare-and-swap on `generation`, increments it exactly once, and verifies the new spec digest. A stale generation returns `None` and performs no write.
- `list_runtime_workloads_due`: returns a bounded (1–500) page where observed state differs from desired state and no active lease exists. Listing is not authorization to launch; the worker must claim before side effects.
- `claim_runtime_workload`: atomically claims an unleased/expired row, increments `fencing_token`, and returns the current record. Lease durations are bounded to one hour.
- `set_runtime_observed_state`: updates only when workload ID, owner, fence, and unexpired lease all match.
- `release_runtime_lease`: clears only the exact owner/fence pair; stale owners cannot clear a successor's lease.

## Invariants

1. Durable desired state precedes cgroup creation. A cgroup directory alone never authorizes process launch or adoption.
2. Desired-state generation is monotonic. Every intent mutation uses an expected-generation CAS; changing intent also increments the fencing token and revokes any current lease so an in-flight reconciler cannot commit stale work.
3. Reconciliation lease ownership is fenced. A new owner increments the token; stale owners cannot commit observations or release a newer lease.
4. The lease expiry is checked on observation writes, not merely when the lease is claimed.
5. The workload cgroup name is derived from the UUID and is not accepted as an arbitrary host path.
6. Spec bytes are retained and integrity-checked against SHA-256; callers must treat secret references and resolved secret bytes according to the existing workload API contract.
7. The record's tenant/app/deployment IDs are persisted as ownership metadata. Authorization checks at the control-plane boundary remain mandatory; this registry is not itself an authorization API.

## Explicitly not enabled yet

P10.01 alone does not launch a persistent workload, reopen an existing cgroup, select a host, implement restart policy, or perform boot-time reconciliation. The complete P10.02–P10.09 increment adds gated host admission, strict cgroup adoption proof, process identity primitives, reconciliation decisions, and qualification scaffolding; it still does not enable public workload execution until the agent launch path and Linux qualification gate are complete. Those require the subsequent P10 slices: (a) host assignment and admission, (b) cgroup identity/adoption proof, (c) atomic process placement and durable PID/start-time identity, (d) restart/stop reconciliation, and (e) crash/duplicate/partition chaos qualification.

## Qualification required

Run the complete workspace with the pinned Rust toolchain, including the new `runtime_workload_registry` integration tests and Clippy. Then test two concurrent reconcilers against one SQLite database, lease expiry and stale-owner writes, process crash between durable intent and cgroup creation, crash after cgroup creation but before observation commit, and restart after host reboot. SQLite single-writer semantics are used for local serialization; multi-host authoritative ownership requires a shared transactional backend and must not be inferred from this local adapter.
