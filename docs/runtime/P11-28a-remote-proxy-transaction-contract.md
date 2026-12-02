# P11.28a — Remote proxy transaction contract

**Baseline:** supplied Slice 26 source archive
**Scope:** shared control-plane/host adapter contract and candidate validation
**Status:** source added; no live proxy activation is enabled

## Transaction identity

Each operation contains a non-nil operation UUID, explicit engine, monotonically increasing proxy generation, expected previous generation and positive immutable deployment fence. The candidate contributes the authoritative app, deployment and server IDs; route host; private IP-literal upstream; port; TLS server name; host identity generation; CA/client-certificate fingerprints; client-key fingerprint; engine-specific configuration and candidate digest. The engine format must match the selected engine. The transaction request digest is deterministic and is used as an idempotency binding, not as an authentication signature.

The `RemoteUpstream` type remains non-deserializable. This prevents tenant/agent JSON from minting trusted remote host descriptors. A host-side request adapter must reconstruct the descriptor from authoritative inventory or validate an authenticated control-plane command against that inventory before creating a transaction.

## Candidate validation

Caddy candidate validation enforces a single exact host matcher and one reverse-proxy handler, one exact IP-literal dial target, explicit `network_proxy.from=none`, HTTPS TLS with the expected SNI, file-backed CA and installed client certificate/key paths under the exact server-ID and host-identity-generation directory. It rejects extra JSON keys, alternate matchers, insecure verification, path traversal and identity files from another server/generation.

Nginx candidate validation accepts only the generated 34-line route template. It checks the single upstream and host, exact upstream socket, a digest-derived upstream name, TLS SNI, verification on, CA/client certificate/key paths under the exact server-ID and host-identity-generation directory, TLS 1.2/1.3, bounded timeout fields, safe path characters and absence of arbitrary includes or plaintext upstream directives.

The candidate digest is recomputed from the same canonical envelope produced by both proxy adapters: engine format, host, serialized `RemoteUpstream`, client-key SHA-256 and exact configuration. Private-key bytes are never serialized into the candidate.

## Receipt semantics

| Phase | Required evidence |
|---|---|
| `Prepared` | Expected previous generation remains active; prior route presence/digest and exact previous config digest are captured. Identical candidate content may already be present in the prior generation. |
| `Committed` | Running proxy worker reports requested generation and exact candidate digest |
| `Restored` | Restore generation is newer than attempted generation and running worker reports the exact captured prior route digest or proves that the route is absent. |
| `NeedsOperator` | State is ambiguous; no successful effect is claimed |

Receipts bind operation digest, engine, server/app/deployment IDs, deployment fence, host, requested generation, expected prior generation, candidate digest, previous route evidence and previous configuration snapshot. Later phase receipts must preserve the exact snapshot captured during prepare. Independent readback is also bound to app, deployment and deployment fence. They are **not self-authenticating**. The eventual host control transport must authenticate the peer with the P11.27 mTLS identity/session protocol and bind the response to that authenticated session.

## Required adapter obligations

`RemoteProxyLifecyclePort` establishes five operations:

1. `prepare_remote_route`: re-resolve current host/deployment policy; re-open identity files beneath the adapter's trusted root with no-follow/private-file checks; recompute CA, client-certificate and client-key fingerprints; validate generation CAS; detect route ownership/collisions; persist the candidate plus exact previous proxy state; and verify that the previous generation is still active before returning `Prepared`.
2. `commit_remote_route`: idempotently apply only the persisted prepared candidate; use engine-specific atomicity (Caddy root ETag/If-Match or Nginx same-filesystem staged file, config test, atomic pointer replacement and graceful reload); do not return `Committed` until independent worker readback verifies exact generation and candidate digest.
3. `inspect_remote_route_operation`: read the durable operation journal without mutation. Return `None` only when the host can prove no external mutation was dispatched; uncertain effects return `NeedsOperator`, never a false absence.
4. `readback_remote_route`: inspect the running engine's loaded worker state, not just the on-disk candidate or a successful reload signal.
5. `restore_remote_route`: require the expected attempted generation, publish the stored prior route/config at a strictly newer generation, then verify active-worker readback before returning `Restored`.

A crash after an external mutation but before durable result recording must be treated as ambiguous and reconciled by operation-journal inspection plus independent worker readback. A timeout, lost acknowledgement, process exit or missing journal record is never proof that the route was not activated.

## Not implemented by P11.28a on the available Slice 26 baseline

- Caddy and Nginx implementations of the lifecycle port.
- A durable transaction journal and recovery scanner on the host (the port defines the read-only inspection contract only).
- Control-plane policy distribution and authoritative descriptor construction.
- mTLS request/response handling through the Slice 33 host gateway. The Slice 33 source archive was not present in the supplied materials; this increment was based on Slice 26.
- Authenticated/attested activation receipts, external reachability probes, deployment-saga transitions, compensation and rollback.
- Rust formatting, compilation, tests and Clippy; the runtime has no `cargo`, `rustc` or `rustfmt` executable.

**Qualification verdict:** P11.28a is protocol groundwork only. P11.28 remains incomplete, and public remote traffic promotion remains disabled.
