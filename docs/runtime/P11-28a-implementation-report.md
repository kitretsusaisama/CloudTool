# P11.28a — Remote proxy transaction contract implementation report

**Implementation baseline:** `Sovereign-Implementation-Slice-26-P11-25f-Receipt-Gated-Saga.zip`  
**Reported but unavailable integration input:** Slice 33 / P11.27b host-side mTLS workload gateway  
**Scope delivered:** engine-neutral transaction, candidate validation, receipt/readback contracts, source regression gate  
**Activation status:** disabled; no remote Caddy/Nginx mutation was added

## 1. Delivered

- Added `RemoteProxyTransaction`, binding a non-nil operation UUID, selected proxy engine, requested generation, expected previous generation, immutable deployment fence and exact remote candidate.
- Revalidates the candidate's canonical SHA-256 envelope before deriving the transaction idempotency digest. The digest is not an authentication signature.
- Added `client_key_sha256` as non-secret candidate metadata and populated it from both Caddy and Nginx candidate builders. Private-key bytes are not serialized.
- Added strict Caddy JSON checks: one exact host matcher, one reverse-proxy handler, exact private-IP dial target, explicit `network_proxy.from=none`, file-backed CA, exact SNI, no insecure TLS switch, fixed five-second dial/handshake deadlines, bounded read timeout and identity files under the exact server ID/identity-generation directory.
- Added strict Nginx checks for the generated 34-line template, exact host/upstream/socket/SNI, mandatory verification, TLS 1.2/1.3, bounded timeouts, safe identity paths and a digest-derived upstream alias. Arbitrary includes and alternate directive shapes are rejected.
- Added `Prepared`, `Committed`, `Restored` and `NeedsOperator` receipts. Prepared state captures prior route presence/digest and whole-config snapshot. Later receipts must preserve that snapshot. Restoration must prove the exact prior route digest or prior absence at a generation newer than the attempted generation.
- Added independent readback binding to app, deployment, server, host, deployment fence, active generation and candidate digest.
- Added `RemoteProxyLifecyclePort` prepare/commit/operation-inspection/readback/restore contract and exported the new types.
- Added 13 Rust unit tests covering engine and generation fencing, candidate tampering, TLS/path restrictions, Nginx alias binding, rollback snapshot integrity, prior-route absence and readback identity.
- Added `scripts/verify-runtime-p11-28a.py` and integrated it into `scripts/verify-runtime-p11.sh`.

## 2. Validation evidence

The full inherited P09–P11 validation script completed all static and SQLite stages and then exited at the required Rust-toolchain preflight.

| Validation | Result |
|---|---:|
| PASS records across inherited + P11.28a gates | 556 |
| FAIL records | 0 |
| P11.28a focused source-contract checks | 37 PASS / 0 FAIL |
| Python compilation, shell syntax and Nginx 34-line fixture grammar | Passed |
| Rust formatting / compilation / tests / Clippy | Not run — `cargo`, `rustc`, `rustfmt` unavailable |
| Caddy/Nginx live mutation and worker readback | Not run |
| mTLS transport and authenticated receipt | Not run |
| Multi-host failure injection and rollback | Not run |

The 13 Rust unit tests are source additions only; they must not be described as passing until run with the pinned workspace toolchain.

## 3. Provenance and integration boundary

The only source archive attached in this session was Slice 26. The user-provided P11.27b / Slice 33 implementation summary and SHA-256 were treated as a report, not as source evidence. Consequently, this patch does **not** contain or integrate the P11.27b host gateway. The patch is explicitly based on Slice 26 and is not labeled as a completed Slice 34 archive.

Before merge, apply this delta to the actual Slice 33 tree and resolve any conflicts against the P11.27b host gateway. In particular, the future mTLS request handler must re-resolve authoritative server/deployment identity, validate the current host identity generation, and authenticate the receipt over the established client session.

## 4. Not implemented

- No Caddy or Nginx implementation of `RemoteProxyLifecyclePort`.
- No durable host transaction journal, crash-recovery scanner or operation lock spanning host processes; only the read-only journal-inspection port contract is defined.
- No control-plane distribution for versioned proxy policy and generation ownership.
- No P11.27b gateway integration, mTLS command transport or receipt authentication.
- No remote prepare/commit, active-generation worker readback, external route probe, restore operation or saga phase transition.
- No public traffic promotion. `deploy.remote` remains parked.

## 5. Next implementation sequence

1. Merge against the actual Slice 33/P11.27b source and re-run the full suite with the pinned Rust toolchain.
2. Implement a durable host journal with unique `(server, host, operation_id)` ownership, immutable request digest, saved prior snapshot, lease/fence checks and crash recovery.
3. Implement engine-specific Caddy and Nginx `prepare` and `commit` adapters with generation CAS and config validation.
4. Add independent loaded-worker readback and authenticated activation receipts over the host mTLS gateway.
5. Implement generation-fenced restore and crash/timeout/restart failure injection.
6. Only then connect proxy activation to the P11 deployment saga and permit traffic promotion after independent probes.

**Verdict:** P11.28a protocol groundwork delivered. P11.28 is not complete and P11 remains incomplete / not production-qualified.
