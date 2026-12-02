# P11.28e — Journal-backed host proxy transaction coordinator

**Status:** Coordinator source implemented; not production-qualified; concrete engine controllers and runtime qualification pending
**Baseline:** P11.28d snapshot/journal handoff (Slice 26-derived archive)
**Scope:** Durable host-side proxy transaction orchestration and recovery groundwork

## 1. Delivered boundary

`sovereign-proxy-snapshot` now exports `RemoteProxyCoordinator` and the
`RemoteProxyHostControllerPort` contract. Previous-config plaintext is never serialized or derived as `Debug`; the
coordinator wraps the write and restore buffers in `Zeroizing<Vec<u8>>` so they
are cleared when the operation scope ends. The coordinator owns the ordering
between the SQLite `RemoteProxyJournalPort`, encrypted rollback snapshot store,
and one engine-specific host controller.

The host controller interface is intentionally narrow. Captured previous-config
buffers are returned as `Zeroizing<Vec<u8>>`, so they are not exposed through
`Debug` or plain unzeroized return values. It must report the selected engine,
stage a candidate and return the exact previous config bytes,
inspect a durable operation, commit a staged operation, read back the running
proxy worker, and restore from an authenticated prior snapshot using a
monotonic generation compare-and-swap. A concrete controller must bind every
request to the exact server/app/deployment/fence/host/candidate identity and
use authenticated agent transport. This slice does not provide that transport
or the concrete Caddy/Nginx controller implementation.

## 2. Prepare ordering

The coordinator follows:

1. Validate the transaction and selected engine.
2. Persist or retrieve the immutable journal `Intent`.
3. Claim the operation lease and fencing token.
4. Inspect host state before retrying a prepare operation.
5. If no host effect exists, stage the candidate and capture the exact prior config. If a host prepare survived a coordinator crash while the journal remains `Intent`, require the host to export those exact prior bytes.
6. Validate the `Prepared` receipt against the immutable transaction.
7. Persist and authenticate the encrypted rollback snapshot under the 28d maintenance lock.
8. Persist `Prepared` plus the snapshot UUID/digest into the journal while retaining the same maintenance lock.

If step 5 finds a host effect but cannot recover the exact snapshot, the
coordinator stops with `ReconciliationRequired`; it does not invent a snapshot
or overwrite the old route. If the journal handoff result is ambiguous, the
snapshot is retained for later reconciliation.

## 3. Commit and recovery

Before commit, the coordinator authenticates the exact snapshot referenced by
the journal. It then inspects the host operation. A `Prepared` host receipt
must be byte-for-byte equal to the journal's immutable prepared receipt before
commit is dispatched. An already-terminal host receipt can be reconciled only
through the same prepared receipt chain.

`Committed` is written only after the host receipt validates and independent
running-worker readback proves the exact engine, server, app, deployment,
fence, hostname, generation and candidate digest. `Restored` requires a
separate readback proving the exact old managed route or its previous absence.
`NeedsOperator` remains terminal and retains the snapshot reference; it is not
reported as a successful activation.

Restart recovery enumerates journal `Intent` and `Prepared` rows. An `Intent`
can be retried only if host inspection proves no operation exists, or if a
prepared host operation can return the exact prior config bytes so the snapshot
can be pinned. `Prepared` operations are reconciled/committed from host state.
Unknown host effects stop for operator reconciliation; timeouts are not
interpreted as absence.

## 4. Compensation boundary

`restore_prepared` compensates only when the journal is still `Prepared` and
the host independently proves that the exact candidate generation is active.
It loads the authenticated prior snapshot, requests restoration with an active
generation CAS, validates the `Restored` receipt and verifies the old route or
its absence at a newer generation before terminal journal persistence.

This is not a general rollback-after-commit API. The current journal schema
makes `Committed`, `Restored` and `NeedsOperator` terminal and forbids
re-leasing terminal rows. A rollback after a committed journal transition
requires a new durable compensating transaction and is not implemented here.

## 5. Validation and explicit gaps

A focused Python verifier checks ordering and fail-closed state transitions;
three Rust tests are authored for snapshot binding and restored-readback
substitution. Rust tests are not executed in this environment because the
Rust toolchain is unavailable. This source verifier does not prove async
runtime behavior, host mTLS identity, concrete proxy mutation, or filesystem
crash semantics.

Still pending:

- Concrete Caddy and Nginx implementations of `RemoteProxyHostControllerPort`.
- Authenticated mTLS request/receipt transport and certificate generation /
  revocation checks on every operation.
- Production `SnapshotKeyProvider` backed by Sovereign host key management.
- Tokio task deadlines shorter than the journal lease and durable lease renewal
  for long-running host operations.
- Concrete candidate staging, engine-specific syntax validation, atomic
  publication/reload, active worker readback and rollback restoration.
- Durable coordinator composition in the actual daemon/agent process.
- Post-terminal rollback as a new operation, retained snapshot enumeration,
  authoritative GC orchestration, Rust fmt/check/test/clippy, and Linux
  multi-process/crash/failure-injection qualification.
- Integration with the separately reported Slice 33/P11.27b gateway; that
  source was not present in the inspected baseline.

**Public proxy promotion remains disabled.** P11.28e is coordinator
infrastructure, not evidence of live public traffic activation.
