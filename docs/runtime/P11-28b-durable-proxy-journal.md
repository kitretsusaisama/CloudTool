# P11.28b — Durable remote proxy operation journal

**Baseline:** P11.28a source increment on the available Slice 26 tree.
**Scope:** SQLite-backed operation intent, host/hostname serialization, expiring journal leases, fence-checked receipt persistence, snapshot reference binding and restart-recovery enumeration.
**Activation:** disabled. No Caddy/Nginx live-config mutation is implemented.

## 1. Operation protocol

The journal lifecycle is:

```text
Intent -> Prepared -> Committed
                   -> Restored
                   -> NeedsOperator
```

`Intent` is inserted before an adapter dispatches any proxy-side effect. The unique partial index on `(server_id, host)` permits only one unresolved `intent`, `prepared` or `needs_operator` operation per hostname. `(server_id, host, generation)` is unique across the operation history.

`Prepared` can be written only by a caller holding the current non-expired journal lease and exact fencing token. It binds the immutable prepared receipt to an opaque snapshot UUID and a SHA-256 digest equal to `receipt.previous_config_sha256`. The snapshot contents are not stored in the relational journal: the future host adapter must write the snapshot to its private, durable snapshot store, fsync and verify it, then call `persist_remote_proxy_prepared`. The adapter must never acknowledge `Prepared` before that ordering is satisfied.

`Committed`, `Restored` and `NeedsOperator` require the exact stored prepared receipt and preserve its prior route evidence, whole-config snapshot digest, and snapshot reference. Terminal receipts are idempotent: a byte-equivalent typed receipt retry returns the existing record. A `NeedsOperator` row retains the hostname reservation and is excluded from automatic recovery claims.

## 2. Lease and concurrency semantics

- Lease owner is a non-nil process UUID; lease duration is bounded to 5–300 seconds.
- The first claim receives fence 1. Reclaim after expiry or by a different owner increments the fence.
- Repeated claim by the same owner while its lease remains live renews expiry without incrementing its fence.
- Every mutating prepare/finish operation compares operation UUID, immutable request digest, owner UUID, fence and persisted unexpired lease in the SQL `UPDATE` predicate.
- Lease claim/release and phase transitions are separately appended to `remote_proxy_operation_event`.
- Operation identity, request JSON, prepared receipt and snapshot reference/digest are immutable; each snapshot UUID is owned by only one operation. Prepared rows require a leased owner, while terminal rows require the lease to be cleared. Events cannot be updated or deleted.
- Recovery scans only `intent` and `prepared`; an active lease may cause a claim conflict, while an expired lease can be reclaimed with a higher fence.

## 3. Data integrity

The migration enforces JSON validity and size bounds, UUID byte widths, lowercase SHA-256 shape, engine and phase allowlists, monotonic generations, one unresolved hostname owner, legal state transitions, non-regressing timestamps, lease tuple completeness, terminal no-reopen behavior and append-only event history.

On every journal read, the adapter deserializes the stored transaction through a private wire DTO and runs the full candidate/identity validation again. This intentionally does not make `RemoteUpstream` generally deserializable from untrusted request bodies. It also rechecks the request digest, typed prepared/terminal receipt transitions, prepared snapshot digest and latest receipt digest.

## 4. Implementation files

- `crates/sovereign-core/src/ports/remote_proxy.rs`: journal phase, lease, record and `RemoteProxyJournalPort`; private validated transaction decoder.
- `crates/sovereign-storage-sqlite/src/remote_proxy_journal.rs`: idempotent begin, bounded lease claim, prepare persistence, terminal transition, typed readback and recoverable scan.
- `crates/sovereign-storage-sqlite/src/lib.rs`: `SqliteState` implementation.
- `crates/sovereign-storage-sqlite/migrations/0054_remote_proxy_operation_journal.sql`: journal/event schema and triggers.
- `scripts/verify-runtime-p11-28b.py`: SQLite-executed state/trigger/fencing tests plus source contract checks.

## 5. Qualification and limitations

The verifier executes the actual migration using SQLite and exercises insert, lease claim, prepare, commit, snapshot substitution rejection, identity immutability, terminal no-reopen, hostname serialization, operator hold and append-only events. This validates the SQL schema and trigger behavior, not the Rust adapter's compiled behavior.

Not implemented in this increment:

- encrypted or filesystem-backed snapshot store, safe atomic snapshot writer, fsync protocol and snapshot garbage collection;
- Caddy admin API or Nginx config-file prepare/commit/restore adapters;
- loaded-worker active-generation readback and external route probes;
- mTLS gateway integration, authenticated receipt transport or proxy-policy distribution;
- coordinator wiring from `RemoteProxyLifecyclePort` to `RemoteProxyJournalPort`;
- deployment saga promotion or rollback wiring.

The only supplied code archive remains Slice 26. This source increment does not include the separately reported Slice 33/P11.27b host gateway and must be merged against that source before gateway integration. Rust formatting, compilation, unit tests and Clippy cannot be executed in the current environment because `cargo`, `rustc` and `rustfmt` are absent. Public application traffic remains disabled.

**Verdict:** durable journal implementation and SQLite invariants added; P11.28 remains incomplete and P11 remains not production-qualified.

## 6. Verification record

- P11.28b focused verifier: **49 PASS / 0 FAIL**.
- P11.28a inherited focused verifier: **37 PASS / 0 FAIL**.
- Full inherited P09–P11 static and SQLite chain: **609 PASS / 0 FAIL**.
- All **47** SQLite migrations, including migration 0054, applied sequentially in the migration qualification test.
- Python verifier compilation and shell syntax checks passed.
- The full gate exits with code **127** at the Rust-toolchain prerequisite. `cargo`, `rustc`, `rustfmt` and `clippy-driver` are unavailable. Therefore Rust formatting, compilation, unit-test execution and Clippy are **not qualified**.

The 609 PASS records are static/source and SQLite-level evidence. They are not a claim of Rust execution, live proxy mutation, mTLS transport qualification or production readiness.
