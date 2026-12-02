# Changelog

All notable changes to Sovereign are documented in this file. The
format is loosely based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> **How to read this file.** The latest unreleased changes are
> at the top. Each released version has a section header
> `## [vX.Y.Z] - YYYY-MM-DD`. The first release (v0.1.0) will
> mark the Phase 0 close-out.

## [Unreleased]

### High availability — P21.01–P21.07 source increments (G6 open)

- Add the `sovereign-ha` crate and `sovereign ha` operator commands for read-only cluster status, three-node provisioning, non-voting replacement joins, journaled promotion/demotion/removal, operation reconciliation, offline migration preparation, encrypted backup/restore and HA receipt/fence schema installation. Replacement promotion now requires an operator-supplied HTTPS endpoint matching the candidate's advertised address and an rqlite `/readyz?sync` barrier.
- Harden node identity and environment-file provisioning, separate initial bootstrap from replacement join units, and use least-privilege ACL roles including `join-read-only`, `ready`, `backup` and `load`. Pin rqlite v10.7.4 and verify published release SHA-256 values.
- Add operation-level parameterized rqlite SQL requests, Strong-consistency reads, single-request Raft transactions, non-retry behavior after uncertain writes, and SHA-256-bound idempotency receipts. Inventory 172 `StoragePort` and 29 `JobPort` methods; do not claim adapter parity or switch daemon composition roots from SQLite.
- Add verified offline SQLite `VACUUM INTO` snapshot preparation, isolated single-node `/boot`, post-restore schema/epoch/integrity checks, monotonic cluster fencing primitives, and encrypted `.sovdr` backup/restore paths. Multi-daemon fencing is not complete because target agents do not yet persist and reject the cluster fence at every side-effect boundary.
- Add the T23/G6 evidence schema and strict artifact validator for 17 scenarios. The example evidence remains `not_run`; no live three-host failover, restore, network partition or 72-hour mixed-load qualification is claimed.
- P21 static source checks pass 74/74 in this environment. P12 SQLite exercises, P13–P20 static checks and P20 resource-budget fixture tests pass. The P11 static verifier still reports five upstream invariants missing (log.fetch bounded/non-following behavior, its regression test, and typed remote-operation handler registration). Rust compilation/tests/fmt/Clippy, live rqlite/TLS/ACL, Docker, three-host runtime tests and G6 sign-off have not been run. P20 G5 and P11 G3 remain blockers. See [`docs/plans/features/21-high-availability.md`](./docs/plans/features/21-high-availability.md) and [`P21-IMPLEMENTATION-REPORT.md`](./P21-IMPLEMENTATION-REPORT.md).

### Performance and scale — P20 source implementation (G5 qualification open)

- Honour a bounded configurable deploy-health deadline with a 100 ms polling cadence for the first two seconds and 500 ms thereafter; record six closed-label deploy-step histograms, wake the engine/reconciler from durable work events, and skip image pulls only when a digest-pinned reference exactly matches the local image digest. Add an executable regression for the digest-hit path; tag references continue to pull.
- Configure SQLite's 16 MiB page cache, in-memory temp storage and 4,000-page WAL checkpoint threshold; optimize after migrations and at daemon shutdown (including server-error exits). Keep the production file pool at one connection until the candidate multi-reader contention test has actually run. Add Linux process RSS and database main/WAL/freelist gauges, periodic footprint refresh, and doctor diagnostics.
- Replace the reconciler's per-app inventory round trips with a single SQLite route-inventory join and randomized equivalence coverage. Add route and audit query performance benches plus a new 100k deployment-history list benchmark for nightly qualification.
- Add `sovereign db size|compact --yes` and `sovereign audit list|export`, with integrity/foreign-key/table-count validation, offline/job guards, rollback retention, immutable-ID bounded JSONL export, private staging, fsync, and no-overwrite publication.
- Add a real subprocess boot benchmark, detached systemd soak control (`start`, `status`, `collect`), full 72-hour duration after a separate five-minute idle preflight, `/proc` RSS/CPU sampling, per-process-lifetime leak-slope checks, and healthy/leak/short-window resource-budget fixtures. Add the nightly 10k-route, 1M-audit, and 100k-deployment-list workflow.
- Fix SQLite audit readback for the `job` and `exec` categories, which were previously collapsed into `system`; add persistence coverage for all 12 audit kinds and a multi-page JSONL export test with 2,053 same-timestamp records, ascending ID verification and a no-mutation assertion.
- Add engine wake regressions for a pre-run retained notification and post-enqueue pickup under the 250 ms target; add a reconciler test proving wake events do not bypass the 500 ms retry backoff after a failed proxy apply; add a `VACUUM INTO` compaction regression proving integrity, foreign-key, row-count, file-shrink and freelist invariants.
- P20 source verifier passes 102/102; deterministic soak resource fixtures pass; P12–P19 static regression verifiers and P12 SQLite exercises pass. This is **not G5 production acceptance**: Rust build/tests/fmt/Clippy, real SQLite and process benchmarks, Docker warm-deploy timings, the concurrency candidate, and the live 72-hour disposable-host soak have not run here. See [`docs/plans/features/20-performance.md`](./docs/plans/features/20-performance.md) and the [performance runbook](./docs/performance-runbook.md).

### Robustness — P19 source implementation (G5 qualification open)

- Add the `sovereign-faults` crate with ten compile-out named fault points, bounded pause/crash actions, opt-in feature propagation, and a child-process abort-isolation test. Deploy recovery now verifies the exact container image and Sovereign ownership labels, adopts the inspected container, starts only Created/Exited states, refuses ambiguous lifecycle states, and releases the app lease before the after-settlement fault point.
- Snapshot populated SQLite databases before forward migrations using `VACUUM INTO`, conservative free-space checks, read-only integrity verification, owner-only permissions and file/directory fsync. A newer-schema guard remains active even when snapshot creation is disabled. Migration lint pins the actual 0061 head, historical version gaps and SHA-256 allowlists for known rebuild/PRAGMA migrations.
- Add stable typed error codes, RFC 9457 Problem Details, request IDs, JSON rejection normalization, append-only CLI exit codes, per-class HTTP admission, bounded route body limits, response-lifetime stream permits, global live-job capacity and idempotent-retry handling, disk-watermark work pause, readiness reporting and strict engine configuration parsing. The shared typed exit mapping is applied to the job CLI storage/operator boundary; wider legacy command migration remains partial.
- Add `scripts/verify-runtime-p19-static.py`; wire P12–P19 static verification and the focused fault-injection child-process test into CI. The P13 closed metrics registry now includes the admission-rejection and disk-low metrics.
- P19 static verification passes 73/73. P12, P13, P14, P15, P16, P17 and P18 source checks pass; P12 SQLite checks pass. This is **not G5 production acceptance**: no Rust build/tests/fmt/Clippy ran here, the full daemon process-kill recovery matrix and test-only effect-journal runtime are not implemented, and live HTTP saturation/disk pressure/crash restart qualification remains outstanding. See [`docs/plans/features/19-robustness.md`](./docs/plans/features/19-robustness.md).


### Disaster recovery — P18 source implementation (production qualification open)

- Add the `sovereign-dr` format crate for streamed age scrypt-encrypted `.sovdr` bundles, authenticated manifests, member SHA-256 verification, canonical path checks, duplicate/special-entry rejection, bounded extraction, and no-clobber publication.
- Add `sovereign dr export`, `inspect`, and fresh-target `import`, including SQLite `VACUUM INTO`, optional config/backup/volume members, portable master-identity re-wrapping under the target-local passphrase, schema/epoch/inventory validation, restore audit, staged external installs, DB-last publication, and no automatic job resume.
- Add export/import dry-runs, bounded volume archive handling, nested-directory and alias regression tests, operator runbook, disposable two-host drill script, weekly DR round-trip requirement, and release evidence fields.
- P18 static verification passes 80/80 source-contract checks and inherited P12–P17 verifiers pass. Rust compilation/tests/format/Clippy and the live two-host restore drill have not run in this environment; Gate G4 remains open. See [`docs/disaster-recovery.md`](./docs/disaster-recovery.md) and [`docs/plans/features/18-dr-export-import.md`](./docs/plans/features/18-dr-export-import.md).

### MCP server — P17 source implementation (qualification open)

- Add a shared 19-tool MCP registry used by stdio and the daemon HTTP endpoint, closed-schema argument validation, mutation confirmation/idempotency, token-scope narrowing, app/job visibility checks, and bounded/redacted tool output.
- Harden the legacy HTTP boundary with bearer-token-bound sessions, exact Origin allow-listing, Host authority parsing, request-size/session bounds, and protocol-version checks; report live proxy route drift rather than trusting generation metadata alone.
- Add tool registry snapshots, conformance tests, operator documentation, OpenAPI protocol metadata, and a P17 static verifier wired into CI.
- This is **not a production-complete MCP release**: the implementation remains on the hand-written 2025-03-26 transport, has no official `rmcp` SDK integration for the current 2026-07-28 protocol, does not provide a durable `backup.create` worker, and has not passed Rust workspace or live MCP client qualification. See [`docs/mcp.md`](./docs/mcp.md) and [`docs/plans/features/17-mcp-server.md`](./docs/plans/features/17-mcp-server.md).


### Developer experience — P14 (source implemented; acceptance open)

- Add structured deployment failure reports with bounded operator/upstream detail, active-secret redaction, deployment-to-job linkage, a dashboard wire DTO/OpenAPI schema, `sovereign explain`, and durable `deploy --watch` checkpoint history with monotonic elapsed-time receipts.
- Add daemon-free `sovereign dev` with configuration-first command resolution, optional vault secret injection, output redaction, loopback health probes, debounced file watching, watcher error reporting, and process-group cleanup (SIGTERM plus five-second grace then SIGKILL on Unix; process-tree cleanup on Windows).
- Add nextest profiles, a timed contributor `dev-check` script, four CI nextest slices, mandatory unsharded workspace tests, Clippy/format/check gates, explicit SQLite upgrade drill, benchmark gate, and prebuilt dependency-audit tooling.
- Align CLI JSON errors and HTTP RFC 9457 Problem Details to the shared `AppError` code/retryability contract; add versioned canonical dry-run requests. Deploy previews explicitly use `transport: local` because this source tree has no deploy-submit HTTP endpoint.
- Add contributor documentation and update `llms.txt` command guidance.
- Static/SQLite verification can be run with `scripts/verify-runtime-p14-static.py` plus the prior P11–P13 regression verifiers. Rust compilation, formatting, Clippy, Rust tests, live daemon/API parity, process-tree qualification, and clean CI remain unverified because this environment lacks the Rust toolchain and a live qualification host. P14 is not production accepted.

### Observability and release qualification — P13 (source implemented; acceptance open)

- Keep `/health` as liveness and expose store/engine-backed `/readyz` readiness; gate the systemd watchdog on readiness.
- Refresh bounded-cardinality operational metrics from authoritative job, schedule, outbox, fleet, certificate, and proxy-generation state; aggregate job metrics in SQLite rather than loading full job histories.
- Add real child-process CLI cold-start, SQLite-backed engine dispatch, and reconciliation benchmarks with absolute budgets, optional measured drift baselines, and an explicit baseline-recording command.
- Add Rust CI gates for format, workspace check/test, Clippy, static P12/P13 checks, and benchmark budgets.
- Add a fail-closed disposable-host soak harness and self-hosted workflow. A repository-owned driver performs a real duplicate deploy on a `soak-` dev app, approval-gated cancellation, and an actual retention prune; the runner also checks the app health URL through Caddy. No soak is claimed as executed.
- Expose protocol compatibility metadata and enforce inclusive `min_protocol..=protocol` ranges for update checks and application.
- Replace unsupported release-evidence claims with a per-release evidence template. Benchmark measurements are not recorded until run on a qualified host.
- Rust compilation, tests, Clippy, measured benchmark baselines, live systemd fault injection, and 24-hour soak qualification remain open; do not treat P13 as production accepted.

### Cloud Providers — P12.1–P12.3 implementation hardening (not production accepted)

- Add encrypted, audited provider credentials with atomic SQLite credential-plus-audit mutations, redacted fingerprints, zeroizing secret handling, and a vault-backed resolver that fails closed on decryption errors.
- Add explicit provider capabilities; make unsupported cloud adapters and the Bare recorder refuse operations instead of fabricating successful pricing, SSH-key IDs, or VM state.
- Add a durable Hetzner provisioning job with a per-server encrypted Ed25519 keypair, strict stable-label SSH-key adoption, numeric provider SSH-key IDs, ownership labels, create-time SSH-key injection, label-based recovery, and real VM ID/IP registration.
- Make enrollment-token recovery deterministic and domain-separated so retries return the same active token without storing plaintext or revoking an already-issued token. Direct `cloud create` is disabled until it can preserve managed ownership and SSH access.
- Keep create outcomes ambiguous and non-reissuing while provider label visibility is uncertain. Wait for Hetzner delete/resize actions to reach terminal success; retain local credentials when deletion is not proven complete.
- Add adapter contract tests for create payloads, SSH-key reconciliation, asynchronous action completion/failure, and numeric resource IDs.
- Rust build/test/format/Clippy and real-provider qualification remain unverified because this environment lacks the Rust toolchain and cloud credentials.

### Native Runtime — P11.28l typed Nginx mixed-route engine adapter (not activated)

- Replace the Nginx local-only generated-file model with a canonical typed manifest for local `DesiredRoute` values and remote mTLS route transactions. Local reconciliation preserves remote routes; legacy files must be upgraded through local reconciliation before remote activation is allowed.
- Add bounded remote route manifest and full-config limits, strict unknown-field parsing, duplicate/engine/generation checks, exact/wildcard route ownership conflict checks and tombstone retention without rendering a public route.
- Split the base64 manifest into 3,000-byte provenance comment chunks because Nginx rejects overlong configuration lines; reassemble continuations with a strict encoded-size cap and add an actual Nginx parser smoke at the full 2 MiB manifest bound.
- Add Rust round-trip/boundary tests for the full-size wrapped manifest and malformed/oversized header rejection.
- Add the loopback-only per-host worker receipt on reserved port 20191, keyed by the full SHA-256 hostname token and bound to route generation, presence and candidate digest. Require Nginx process/socket attestation and strict bounded HTTP response parsing.
- Implement `RemoteProxyEnginePort` for Nginx prior-state capture, candidate preflight, per-host generation-CAS commit, active readback and restoration. Commit uses cross-process locking, full-config `nginx -t`, atomic publish, graceful reload and target-worker receipt; restore preserves unrelated current routes and uses a new-generation tombstone for prior absence.
- Add Rust regressions for mixed-model preservation, tombstones, probe token consistency and ownership conflicts, plus an optional isolated Nginx 1.26.3 parser smoke for representative mixed and tombstone configs. The smoke does not perform live mutation or execute Rust rendering.
- Rust formatting/check/test/Clippy remain unverified because the Rust toolchain is absent. Post-terminal compensation, Slice 33/P11.27b gateway integration, live Nginx mutation and multi-host qualification remain pending. Public traffic promotion remains disabled.


### Native Runtime — P11.28k durable host controller and Caddy engine adapter (not activated)

- Add the `RemoteProxyEnginePort` contract for bounded prior-state capture, engine-specific preflight, generation-fenced commit, exact readback and restore using zeroizing snapshot bytes and redacted diagnostics.
- Add `sovereign-proxy-host-controller`, implementing `RemoteProxyHostControllerPort` over the host-local journal, encrypted snapshot store and selected engine adapter. It writes Intent before host mutation, claims journal fences, validates the captured config against the candidate preflight digest, pins the encrypted rollback snapshot before Prepared, verifies it before commit, reconciles ambiguous commit by readback, and only records Committed/Restored after exact state verification.
- Add `CaddyProxy: RemoteProxyEnginePort`. It uses full candidate syntax validation, root-config ETag compare-and-swap, a remote-specific generation marker bound to the exact `srv0.routes` JSON digest, process/socket attestation around mutation/readback, exact candidate readback, and snapshot restoration only when the complete current server object is still the exact candidate-derived object.
- Make remote and local Caddy generation-marker namespaces distinct. Remote readback now rejects a changed route array when its remote generation marker has not advanced. The Caddy commit retry first recognizes an already-active exact candidate before attempting preflight, preserving idempotent recovery after an ambiguous successful PATCH.
- Keep Caddy route replacement fail-closed when the target host already exists, including wildcard or unparsed matchers. Nginx remains syntax-preflight-only: its current local `DesiredRoute` model cannot safely preserve mixed local and remote mTLS routes, so no opaque text append or lossy route parser is introduced.
- This remains Slice 26-derived; Slice 33/P11.27b gateway source is not supplied. Caddy is not installed in this environment, Rust tools are unavailable, Nginx has no `RemoteProxyEnginePort` implementation, and public traffic promotion remains disabled.

### Native Runtime — P11.28j engine-specific candidate syntax preflight (not activated)

- Add the shared `RemoteProxyCandidatePreflightPort` and transaction-bound `RemoteProxyCandidatePreflight` evidence, including operation digest, exact server/app/deployment identity, deployment fence, engine, candidate digest, active-config digest, validation method and timestamp. Evidence is not a prepare/commit receipt and cannot authorize promotion.
- Caddy preflight clones the complete admin `/config/` JSON, inserts the exact remote candidate before existing routes, rejects route-ID reuse, unparsed host selectors and exact/wildcard conflicts, writes a private exclusive mode-0600 config file, and validates it with the exact `/proc/<pid>/exe` owning the loopback admin socket. Recheck active config and process/socket identity after validation.
- Nginx preflight holds the existing cross-process route lock, verifies the loaded worker generation, checks managed hostname conflicts, wraps the actual generated mTLS snippet in a bounded standalone `http {}` config, and invokes the configured Nginx binary with `-t`; it removes the staging file and rechecks live digest and worker generation.
- Change the Caddy identity reader to place bounded read buffers directly in `Zeroizing<Vec<u8>>`, preventing a private-key read from reallocating into an uncleared old allocation. Reconcile Cargo.lock direct dependency lists for the Caddy/Nginx manifests.
- Add core/Caddy/Nginx regressions, focused source-contract verification and an optional actual Nginx parser smoke test built from the renderer's raw template with OpenSSL-generated certificate fixtures.
- This is preflight only: no remote host-controller prepare/commit/inspect/readback/restore, authenticated receipt or live proxy mutation is wired. Nginx tests a standalone snippet rather than every production include/module; Slice 33 gateway source remains absent. Public traffic promotion remains disabled. Rust formatting/check/test/Clippy remain unverified without the toolchain.


### Native Runtime — P11.28h enrolled proxy peer identity and protected activation key lifecycle (not activated)

- Add SQLite migration `0056_remote_proxy_peer_certificate_registry.sql` for immutable leaf-certificate SHA-256 enrollment, exact host/trust-generation binding, audited enrollment and one-way revocation. Enrollment is allowed only for healthy hosts; registry reads re-check host health and current revocation.
- Add a bounded DER subjectAltName parser and `RegistryBackedRemoteProxyMtlsPeerIdentityResolver`. It recomputes the exact leaf fingerprint, accepts exactly one URI SAN in `spiffe://sovereign/proxy/<server-uuid>`, and validates the fingerprint, server, trust generation, validity and revocation record on each new TLS connection. Rustls remains responsible for chain, date and client-auth EKU validation.
- Add `ProtectedFileActivationKeyProvider` using the existing injected `SecretsPort`; key bytes are encrypted at rest, held in zeroizing buffers and loaded only from a service-owned 0700 directory with 0600 no-follow files. Writes use bounded cross-process `flock`, atomic temporary publication, fsync, rename and authenticated readback.
- Add schema-v2 key rotation with a 150–600 second previous-key overlap, at most seven live previous keys, and an append-only 512-entry key-ID tombstone list. Reusing a retired key ID is rejected; rotation fails closed at tombstone capacity.
- Keep certificate issuer/CA trust distribution and the real `ClientCertVerifier` composition external: Slice 33/P11.27b source is still unavailable and is not merged. The HMAC keyring requires a production `SecretsPort` injected by the host composition root. Concrete Caddy/Nginx `RemoteProxyHostControllerPort` adapters and live proxy activation remain pending; public traffic promotion remains disabled. Rust compilation, tests, formatting and Clippy remain unverified without the Rust toolchain.

### Native Runtime — P11.28f authenticated proxy activation protocol groundwork (not activated)

- Add versioned remote proxy activation request/envelope for prepare, inspect, commit, readback and restore, bound to the full validated transaction, random request ID, one-time nonce, expiry window and restore-generation CAS.
- Authenticate a domain-separated HMAC-SHA-256 frame that includes the exact verified proxy SPIFFE identity and leaf certificate SHA-256. Keep key bytes in zeroizing memory; enforce 5–120 second request TTL and 0–30 second clock skew.
- Add migration `0055_remote_proxy_activation_replay.sql` and a SQLite-backed replay port. Nonces are atomically claimed by `(certificate_sha256, nonce)`; the exact expired key is removed and at most 256 other expired rows are reclaimed per claim, all in the same transaction. A unique key arbitrates concurrent requests.
- Keep expiry strict: clock skew applies only to the not-before boundary, never after expiry, so the replay ledger cannot prune a nonce while the signed envelope remains acceptable. Redact nonce, MAC and route configuration from activation request/envelope `Debug` output; zeroize the HMAC key even when constructor policy validation fails.
- Add core regressions for peer binding, HMAC tampering, wrong peer, expiry-before-consumption and replay; add SQLite tests for one-time use, certificate namespace separation, malformed claims, expiry and concurrent independent-pool claims. The focused SQLite/source verifier executes migration 0055; Rust tests remain unexecuted because the toolchain is unavailable.
- This protocol layer is intended to run inside mTLS, but it does not implement a TLS listener or certificate verification. The verified-peer value must be constructed by the actual mTLS acceptor; the Slice 33 gateway archive was not supplied. Protected key-provider integration and concrete Caddy/Nginx host-controller adapters remain pending. Public proxy promotion remains disabled.

### Native Runtime — P11.28d cross-process snapshot maintenance lock (not activated)

- Add a stable service-owned `.maintenance.lock` opened relative to the pinned snapshot-root descriptor with `O_NOFOLLOW`; reject symlinks, non-regular files, wrong owner, unsafe modes, hard links and non-empty lock files.
- Acquire an exclusive kernel `flock` with bounded 1 ms–30 second contention handling, EINTR retry and explicit timeout. Bind the guard to the exact snapshot-root and lock-file device/inode identities and revalidate the lock path before mutation.
- Require the maintenance guard for snapshot `put`, `delete` and `collect_garbage`, preventing uncoordinated mutation API calls. The caller must retain it across snapshot write plus journal `Prepared` pin, or journal retained-reference scan plus GC.
- Add async `persist_prepared_with_snapshot`: validate the immutable receipt and lease fence, run snapshot I/O on Tokio's blocking pool, commit the snapshot reference through `RemoteProxyJournalPort`, and retain the same guard until the journal call returns. Ambiguous journal failure deliberately leaves the immutable blob for reconciliation.
- Preserve the stable lock file during GC; add adversarial tests for independent-handle contention, wrong-root guard use, lock-file symlink replacement and historical-key reads across key rotation.
- The production key provider and actual SQLite/host-handler lock wiring remain pending. Static checks do not execute Rust or qualify Linux crash/lock behavior. Automatic production GC and public proxy promotion remain disabled; baseline remains Slice 26 lineage, not Slice 33.

### Native Runtime — P11.28c encrypted proxy rollback snapshot store (not wired to activation)

- Add `sovereign-proxy-snapshot`, a host-local immutable blob store with mandatory XChaCha20-Poly1305 encryption, externally supplied/rotatable key IDs, zeroizing 256-bit key material and AEAD binding to operation UUID, snapshot UUID, plaintext size and SHA-256.
- Pin the private root directory using descriptor-relative `openat` traversal with `O_NOFOLLOW`; require service-UID ownership and mode 0700. Store blobs using UUID-only names and mode 0600; bound snapshot reads (8 MiB default, 64 MiB hard ceiling).
- Fsync encrypted temp files, publish without replacement, unlink temp aliases, fsync the directory, then reopen/authenticate/read back exact bytes before returning from `put`. Exact retries are idempotent; identity reuse with different bytes is rejected.
- Add integrity-on-open, bounded retained-set garbage collection, stale-temp cleanup and Rust tests for tampering, identity substitution, symlinks, concurrent puts, digest mismatch and retention behavior.
- This crate is not yet wired to a production key provider, remote proxy host handler, SQLite journal or Caddy/Nginx adapters. Rust tests/format/check/Clippy are pending because the toolchain is unavailable. P11.28 activation and public traffic promotion remain disabled; baseline remains Slice 26/P11.28b, not Slice 33.

### Native Runtime — P11.28b durable remote proxy operation journal (not activated)

- Add a SQLite-backed remote proxy journal with an explicit `Intent -> Prepared -> Committed/Restored/NeedsOperator` state machine; record operation intent before any future proxy-side dispatch.
- Enforce one unresolved operation per `(server_id, host)` and unique per-host generations, with SQL guards for immutable request identity, immutable prepared receipt/snapshot evidence, legal transitions and terminal no-reopen behavior.
- Add bounded 5–300 second host-process leases, monotonically increasing fencing tokens, compare-and-swap predicates for prepare/finish and append-only journal events for lease and phase changes.
- Persist the exact prepared receipt plus opaque rollback snapshot UUID and digest; require the snapshot digest to match `previous_config_sha256`. The future host adapter must durably persist and fsync the snapshot before acknowledging prepare. Snapshot contents are not stored in the SQLite journal.
- Rehydrate persisted transactions through a private wire DTO that immediately re-runs candidate validation, without making `RemoteUpstream` generally deserializable; revalidate request/receipt/snapshot digests on reads and make same-receipt finish retries idempotent.
- Add migration `0054_remote_proxy_operation_journal.sql`, `RemoteProxyJournalPort`, `SqliteState` implementation and a SQLite-executed P11.28b verifier. The verifier covers phase transitions, leases, fences, hostname exclusion, snapshot immutability, terminal state and append-only events. The focused verifier finishes 49/49; the inherited P09–P11 static/SQLite chain finishes 609 PASS / 0 FAIL and applies all 47 migrations sequentially. Rust fmt/check/test/Clippy remain unverified because the toolchain is missing.
- This is durable journal/storage work only: no encrypted snapshot-store implementation, Caddy/Nginx lifecycle adapters, mTLS transport, worker readback, external probes or deployment-saga promotion is wired. It remains based on Slice 26 and is not merged with the separately reported Slice 33/P11.27b gateway. Rust qualification is pending because the Rust toolchain is unavailable in this environment.

### Native Runtime — P11.28a remote proxy transaction contract (not activated)

- Add an engine-neutral remote proxy transaction envelope binding operation UUID, selected Caddy/Nginx engine, monotonic proxy generation, expected previous generation, immutable deployment fence and exact remote route candidate.
- Add a canonical candidate digest check that covers engine format, route host, app/deployment/server identity, private upstream, host identity generation, client-key fingerprint and rendered config; carry the client-key fingerprint as non-secret candidate metadata.
- Reject Caddy/Nginx format substitution and validate Caddy's exact mTLS reverse-proxy shape, file-backed CA, explicit no-ambient-proxy setting, client certificate/key paths and SNI.
- Validate Nginx remote snippets against the bounded generated template, including exact host/upstream, CA/client material, TLS verification, SNI, TLS 1.2/1.3 and bounded timeout directives; reject include injection and insecure/plaintext directives.
- Define identity-bound prepared/committed/restored/operator-hold receipts, require exact generation and candidate digest proof for commit, and add independent active-route readback validation.
- Define the `RemoteProxyLifecyclePort` prepare/commit/operation-inspection/readback/restore contract. Adapter implementations, durable host journal, control-plane distribution, mTLS request handling, authenticated receipts, proxy traffic promotion and restoration remain pending.
- Add core unit tests for transaction generation/engine fencing, candidate tampering, Caddy/Nginx security-shape validation, exact committed-receipt verification and restoration snapshot checks. Rust toolchain qualification remains unverified in this environment.
- This is an isolated source increment based on the supplied Slice 26 archive; it has not been merged with the separately reported Slice 33/P11.27b host gateway.

### Native Runtime — P11.25f receipt-gated remote deployment saga phases (not dispatched)

- Require the deployment's current job fence and unexpired `running`/`inspecting` lease before any saga phase update; check it in the storage transaction and a database trigger. A prior valid semantic receipt may be reused by a new attempt, but an expired attempt cannot advance state.
- Require the exact acknowledged worker step receipt in the same SQLite write transaction before the saga records image resolution/pull, container creation, container start or health verification.
- Bind receipts to app/deployment/server identity, immutable deployment fence, spec digest, canonical operation/step key and exact result fields; verify pinned image, container ID/name/host port/image, start state and health result.
- Add migration 0053 database-side guards against unreceipted or mismatched effect-phase updates and noncanonical receipt step keys. Reuse the existing receipt primary key rather than deduplicating or rewriting historical records.
- Add Rust regression coverage for caller-supplied phase fields without a receipt and adversarial SQLite cases for wrong digest, missing receipt, wrong runtime identity, mismatched health latency, noncanonical step key, stale/expired command ownership and immutable cross-attempt receipt reuse.
- Keep `deploy.remote` parked before external effects. Dispatcher, proxy activation, rollback, crash-safe recovery and production acceptance remain incomplete. Rust formatting/compilation/tests/Clippy and live Linux G3 remain unverified until run with the pinned toolchain and test environment.


### Native Runtime — P11.25b typed remote deployment worker steps (not dispatched)

- Add strict `deploy.image_pull`, `deploy.container_create`, `deploy.container_start`, and `deploy.health_verify` command handlers while keeping generic `deploy.remote` disabled.
- Verify canonical deployment-spec SHA-256 plus exact server/fence binding against each authenticated command envelope; require immutable repository-qualified OCI SHA-256 pins and reject repository or digest rebinding.
- Create only canonical app/deployment containers with reserved ownership labels and an ephemeral loopback host binding; inspect before create and read back exact container ID, image, labels, state and published binding.
- Make container-create retry adopt only the exact owned `created` or `running` container; start only from `created`, verify exact runtime identity after start, and bind health evidence to the same still-running container with unchanged restart count and host binding.
- Bound pull/create/start/inspect/health operations; timeout after a mutating call remains ambiguous and requires exact inspection before retry. Emit receipts carrying app/deployment/server/fence/step/spec digest identity.
- Add adversarial worker tests and 27 P11.25b static source contracts. The control-plane saga still parks before agent effects and does not dispatch these primitives; durable saga receipts, resource policy, compensation, proxy activation, promotion and rollback remain unimplemented. Rust compilation/tests/Clippy and Linux G3 qualification remain outstanding.

### Native Runtime — P11.25a durable step-scoped agent command identity

- Add `step_key` to durable agent-command identity so one job fencing epoch can represent multiple independently idempotent workflow steps.
- Add SQLite migration `0051_agent_command_step_key.sql`; preserve historical command rows and IDs in the `legacy` step namespace, and enforce uniqueness on `(job_id, fencing_token, step_key)`.
- Add bounded lowercase-ASCII step-key validation and deterministic UUIDv5 derivation for each job/fence/step tuple while retaining historical command ID derivation for legacy commands.
- Reject re-enqueue attempts that try to rebind an existing step to another server, kind or parameter payload. Add an explicit `new_with_step_key` handler constructor so workflow step identity is independent of command kind.
- Bind agent execution markers to command ID, fence, step key, command kind and SHA-256 of exact parameter JSON; validate these fields against the authoritative command row before recovery replays an acknowledgement.
- Add SQLite migration/immutability tests, multi-step command integration coverage, agent recovery identity tests, and 15 P11.25 static source contracts.
- This is identity and recovery infrastructure only; P11.25b adds typed image-pull/create/start/health worker handlers, but the control-plane saga still does not dispatch them. Durable saga receipts, resource policy, proxy activation, promotion, compensation and rollback remain disabled. Rust compilation/tests/Clippy and live Linux G3 qualification remain outstanding.

### Native Runtime — P11.23 Nginx authenticated remote-upstream candidate parity (not activated)

- Add explicit `RemoteRouteConfigFormat` tagging for Caddy JSON and Nginx HTTP snippet candidates.
- Implement Nginx read-only remote candidate generation with private-IP HTTPS upstream, exact SNI/verification name, CA-backed certificate verification, mTLS client certificate/key, TLS 1.2/1.3 and bounded timeouts.
- Validate canonical private identity directories, no-follow bounded single-link PEM files, owner-only key permissions and CA/client-certificate fingerprints; zeroize key bytes after computing the candidate digest.
- Bind candidate digest to engine format, remote identity descriptor, host, rendered snippet and actual private-key digest. Reject unsafe Nginx path characters instead of quoting untrusted paths.
- Add tests for candidate secrecy, key rotation, identity tampering, TLS directives and no live-config mutation. Remote route activation, remote deploy/rollback and saga promotion remain disabled.

### Native Runtime — P11 live Caddy process/version preflight (remote route activation still disabled)

- Raise the minimum Caddy version for any future remote-upstream config activation to v2.11.1: v2.10.0 is the schema floor for `network_proxy: { "from": "none" }`, but Caddy versions before v2.11.1 are affected by CVE-2026-27589 in the local admin `POST /load` path.
- Add a Linux-only preflight that resolves the exact PID owning the configured `127.0.0.1:<port>` admin socket through `/proc/net/tcp` and `/proc/<pid>/fd`, rather than trusting an unrelated `caddy` executable found on PATH.
- Execute `/proc/<pid>/exe version` without a shell; require the `caddy` process name, a root-owned non-group/world-writable executable, a stable PID start time and unchanged socket ownership before and after the probe.
- Reject prerelease versions, non-loopback admin endpoints, wildcard-bound listeners, ambiguous socket owners, deleted/replaced binaries, restricted `/proc` visibility and unsupported non-Linux platforms.
- Add unit coverage for version parsing, loopback socket parsing, ambiguous listeners and endpoint constraints; extend the P11 remote-upstream source-contract verifier.
- The preflight is a point-in-time diagnostic/guard, not a lease or activation receipt. It is not yet wired into any remote route mutation because the adapter still has no remote apply method; remote deploy/rollback and saga promotion remain disabled pending authoritative descriptor creation, mTLS agent verification, config CAS/apply/readback, live route probes and rollback.

### Native Runtime — P11 authenticated remote-upstream candidate contract (not activated)

- Add typed `RemoteUpstream`, `RemoteRouteRequest` and `RemoteRouteCandidate` values to the proxy port. Remote upstream descriptors are not deserializable from untrusted JSON; they require an authoritative control-plane host/deployment lookup before use.
- Validate non-nil app/deployment/server IDs, RFC1918 IPv4 or IPv6 ULA literals, unprivileged non-reserved ports, canonical non-wildcard TLS DNS names, and lowercase SHA-256 fingerprints. Reject public, loopback, link-local, multicast, unspecified, broadcast and IP-literal route hosts.
- Implement a read-only Caddy remote-route candidate builder using upstream TLS verification, an installed CA file trust pool, a proxy client certificate/key, explicit TLS server name, bounded timeouts and `network_proxy: { "from": "none" }`; the Caddy JSON schema requires v2.10.0+, but activation is gated to v2.11.1+ due CVE-2026-27589; never disable TLS verification.
- Read host-scoped identity material from a fixed UUID/generation path; require canonical private directories, no symlink/hardlink/special-file access, bounded PEM files, no-follow/nonblocking opens and owner-only private-key permissions. Zeroize key bytes after computing their candidate-only digest.
- Bind the candidate digest to route host, app/deployment/server identity, IP/port, identity generation, CA/client certificate fingerprints, client-key hash and rendered Caddy JSON. Do not expose private-key bytes in config or diagnostics.
- At the original Slice 15 baseline Nginx candidate generation was unsupported; P11.23 adds its read-only renderer. Candidate generation remains non-activating and is not a commit/activation receipt.
- Add a P11 remote-upstream source-contract verifier and documentation of authoritative descriptor, port-policy, agent-side mTLS, proxy egress, readback and G3 blockers.
- Explicit limitation: authoritative host/deployment descriptor resolution, identity issuance/rotation/revocation, agent mTLS listener, app-port-policy cross-check, config validation/application, generation-CAS route promotion and live route probes are not implemented. The Linux Caddy version preflight is a point-in-time read-only process attestation and is not yet wired to a mutating route operation. Deployment promotion and remote deploy/rollback remain disabled. Rust and real-certificate/two-host qualification are required.


### Native Runtime — P11.13–P11.20 durable remote deployment saga (not enabled)

- Add a versioned, canonical, secret-free `RemoteDeploySpec` bound to app, deployment, target server and the creating job fence. Persist the real caller fence rather than a hard-coded epoch.
- Add SQLite migration `0050_remote_deployment_saga.sql` with a durable phase row and append-only generation event ledger; saga creation and its initial event commit in one transaction.
- Enforce immutable spec identity, generation CAS, monotonic fencing, immutable image digest pin before `image_pulled`, canonical container identity before `container_created`, and exact bounded health evidence before `health_verified`.
- Reject secret/environment/ciphertext/credential and mount/bind/volume fields from the durable spec. Require exact compensation evidence before a saga can enter `compensated`, distinguishing no-effect pre-pull abort, retained image cache with workload absence, and exact container stop/remove/absence proof.
- Connect `RemoteDeployHandler` to deployment-record and saga-intent persistence, then park in `needs_operator` before any agent-side effect. The old unsupported `deploy.remote` agent command is not enqueued.
- Keep rollback fail-closed. Block proxy promotion because the current `ProxyPort` only supports loopback upstreams; a numeric generation is not accepted as proof of an authenticated remote route.
- Add a bounded recovery cadence that parks stale ambiguous sagas for operator inspection rather than blindly replaying create/start or claiming compensation.
- Add SQLite failure-boundary and static source-contract tests plus the P11.13–P11.20 runbook and Linux two-host G3 matrix.
- Explicit limitation: image digest resolution/transfer, remote create/start/health executor, remote upstream proxy, actual compensation and full automatic effect reconciliation are not implemented. P11 remote deployment and rollback remain disabled; Rust and live G3 qualification are still required.


### Native Runtime — P11 operator-facing runtime inspection

- Add `sovereign server inspect <host> --app-id <UUID> --deployment-id <UUID>` as the operator-facing producer for the existing fenced `app.describe` worker command.
- Intercept `server inspect` and `server logs` under `--dry-run` so neither command submits a durable job nor contacts a worker during a dry run.
- Persist inspections as normal durable jobs and settle them through the existing command delivery lease, agent session epoch, and terminal acknowledgement path.
- Require a healthy Agent/Canary host, an exact app/deployment match, and an originating deployment job whose `target_server` equals the requested host; missing ownership evidence fails closed.
- Permit read-only inspect/log operations for Starting, Healthy, and Failed deployment records; keep destructive `app.stop` restricted to Healthy deployments.
- Return runtime-observed container state without claiming application health or traffic promotion.
- Add status-policy regression tests and raise the P11 source invariant gate to 102 checks.
- Keep deploy/rollback disabled until operation idempotency, image/spec transfer, health evidence, proxy promotion, compensation, and recovery are implemented and qualified.

### Native Runtime — P10.02–P10.09 integrated implementation increment

- Add enrolled-host inventory, boot-incarnation fencing, capability/isolation matching, freshness checks, and bounded CPU/memory/PID admission reservations.
- Add SQLite assignment triggers that reject stale host/workload generations, over-capacity CPU/memory/PID reservations, and premature release before a terminal empty observation.
- Add host-generation-bound workload assignments; refuse silent cross-host migration while the previous assignment remains reserved.
- Add UUID-canonical persistent cgroup adoption and kernel limit readback; persistent cgroups are admitted only through the P10 registry allowlist path while P09 default startup remains strict.
- Add process identity evidence using host PID, `/proc/<pid>/stat` start time, boot ID, PID namespace inode, unified cgroup membership, and pidfd verification.
- Add write-ahead launch attempts bound to workload generation, lease fence, host generation, and host boot ID; interrupted pre-PID attempts can be invalidated after reboot.
- Add fenced process-observation commit, empty-cgroup-evidence-gated launch abort, stop authorization, cgroup.kill termination, and assignment release guards.
- Add a pure restart/boot-recovery planner that distinguishes PID absence from identity mismatch, quarantines unexpected cgroup processes, inspects unresolved `Creating` attempts, and preserves stopped intent after reboot.
- Add P10 host-admission/recovery regression tests, a 16-case failure-injection matrix, source/SQLite verification scripts, and an integrated implementation runbook.
- Keep tenant workload execution and automatic broker-startup reconciliation disabled: the production `clone3` + namespace/rootfs + `execve` supervisor, authenticated host enrollment transport, and broker recovery loop remain acceptance blockers.

### Native Runtime — P11 per-server agent session fencing

- Add migration `0049_agent_instance_lease.sql` with one active agent instance UUID, a monotonic epoch and lease expiry per enrolled server.
- Add a private per-state-directory kernel `flock` guard using no-follow open and regular single-link mode-0600 validation.
- Require a fresh agent process identity claim before marker recovery or command polling; renew the server-side 180-second lease through heartbeats.
- Bind command polls, inspection and terminal acknowledgements to the current instance UUID and epoch. Make command claim and ack transactions acquire the SQLite write reservation before session validation, serializing control-plane transitions with takeover.
- Advance the epoch on lease reclamation even when the same instance UUID is reused after expiry; reject stale poll/ack/release attempts.
- Add regressions for one-live-instance admission, renewal, takeover, same-UUID epoch advancement, stale acknowledgements and successor redelivery.
- Preserve the limitation that an already accepted Docker/Podman side effect cannot be retroactively cancelled after session fencing; deploy/rollback remain disabled and P11 remains not production complete pending Rust and multi-host qualification. The SQLite lease is authoritative only for a single control-plane writer; HA control planes need a shared strongly consistent store or consensus-backed fencing.

### Native Runtime — P11 Fleet security increment

- Replace the fail-open enrollment sequence with a single SQLite transaction that consumes the one-time enrollment credential, revokes prior agent credentials, creates the replacement bearer credential, records protocol/version metadata, changes eligible server state and appends an audit event.
- Reject enrollment against ineligible roles, draining/terminal hosts, consumed/revoked credentials and tokens at or beyond their expiry instant.
- Persist agent protocol versions on heartbeat and block command dispatch with an explicit upgrade-required response when the protocol does not match.
- Remove raw enrollment tokens from command-line arguments and parsed-CLI tracing; use a hidden prompt or an explicitly supplied private token file.
- Require TLS outside loopback, disable HTTP redirects on secret-bearing requests, bound enrollment responses and validate returned server identity, bearer-token encoding and protocol.
- Write credential/config/command-marker files atomically beneath a private agent directory; require exact mode 0600, a regular single-link file, and reject symlink/special-file paths.
- Persist interrupted command markers and retry ambiguous acknowledgements after agent restart. Ensure the background heartbeat task is aborted on all exit paths.
- Require command acknowledgements to be terminal, bounded and compare-and-set from `dispatched`; prevent duplicate/late acknowledgements from overwriting terminal outcomes.
- Keep remote command execution fail-closed until the production worker `RuntimePort`, inspect/recovery, health checks and compensation semantics are wired. The agent must not fabricate command success.
- Add P11 static/SQLite contract checks and a repeatable `scripts/verify-runtime-p11.sh` acceptance gate.
- P11 remains partial: Rust compilation/tests, long polling and safe command reclaim, full inspect/recovery, per-server throttling, drain/decommission, and multi-host G3 qualification are not yet complete.

### Native Runtime — P09 cgroup v2 hardening
### Native Runtime — P09 cgroup v2 hardening

- Require both `nr_descendants` and `nr_dying_descendants` in `cgroup.stat`; missing, malformed or duplicate teardown counters fail closed rather than being interpreted as zero.
- Read back `cgroup.max.depth` and `cgroup.max.descendants` after configuring the delegated workload subtree.
- Resolve broker membership across all visible cgroup2 mount views rather than failing on the first unrelated bind-mounted subtree.
- Add regression coverage for incomplete cgroup statistics, hierarchy-limit mismatch, duplicate/unsafe membership entries and multiple cgroup2 mount views.
- Make the live systemd gate verify the exact installed unit, reject drop-in overrides and active-service interference, and clean up partial starts.
- Remove the premature public persistent-workload reopen API; defer cgroup adoption until P10 supplies authoritative state, lease/generation fencing and policy readback.

### Native OCI Image and Rootfs (P07)

- Added verified SHA-256 blob storage, OCI descriptor/config/manifest validation,
  and ordered image-config DiffID binding.
- Added bounded tar/gzip/zstd layer extraction, explicit UID/GID translation,
  retained OCI whiteout metadata, base-to-top rootfs composition and crash-safe
  completion markers.
- Added a single-composed-lower OverlayFS layout and a P07 validation script.
- Reject xattr/ACL PAX extensions until a reviewed allowlist exists; do not silently
  strip file capabilities or ACL metadata from images.
- Reject short or changed source-file reads during rootfs materialization.
- Bound layer/rootfs completion-marker reads, require no-follow private regular files,
  and document that provenance markers do not replace full-tree integrity verification.
- Require `tar >=0.4.46` to include upstream PAX-header desynchronization fixes.

### Fixed

- Corrected descriptor-relative final-component type checking in the rootfs path resolver.
- Kept recursive materialization anchored at the pinned rootfs descriptor.
- Bound rootfs cache identity to ordered layer digests and image-config DiffIDs.


### Security and Runtime Foundations

- **Runtime source provenance baseline.** Added a reproducible audit script and
  machine-readable SHA-256 inventory for the exact Cloud.zip and Kiri source
  archives used by the Sovereign native-runtime programme. The archive does
  not include Kiri Git metadata, so the upstream commit remains to be pinned
  before a maintained fork is created.
- **Fail closed on unverified build artifacts.** Removed the synthetic UUID
  digest fallback. Builds now require a verifiable immutable SHA-256 digest
  before producing a release outcome. The parser normalizes repository-qualified
  digests and rejects tags, malformed encodings and unsupported algorithms.
- **Hardened build-context staging.** Build workspaces are created privately,
  context copying is bounded by entry/byte/depth limits, escaping symlinks and
  special files are rejected, internal relative symlinks are preserved, Unix
  final-file opens use `O_NOFOLLOW`, hard-linked files are rejected and special
  permission bits are stripped.
- **Do not silently ignore user namespace remapping.** The transitional Docker
  adapter now rejects explicit `userns=remap` requests it cannot verify rather
  than inheriting an unknown daemon default.
- **Remove unsafe host networking fallback.** The legacy CLI builder no longer
  maps `BuildNetwork::Registry` to host networking. It fails closed until a
  dedicated allowlisted egress path is implemented by the native build worker.

### Added

- **The doctor now checks the certificates.** `sovereign doctor` — the
  on-call's first command, at 3am and in the morning — said nothing
  at all about certificates. The runbook's CertExpiring playbook
  pointed at checks that do not exist (`proxy.caddy_config_valid` does
  not look at expiry; `network.caddy_ocsp_stapled` was never built),
  so the alert and the doctor disagreed about the same failure.

  A new `network` check group (3 checks, the shape every V0 category
  has) makes the alert real:

  - **`le_renewal_timer`** — the `sovereign-le-renew.timer` unit is
    installed **and enabled**. Without it nothing renews anything,
    and the certificate looks fine right up until the day it does not.
  - **`le_certificates_valid`** — the issued certificates are not
    about to expire. Fails inside 7 days, warns inside 21. The
    **worst** certificate decides the verdict: a host with one
    expiring certificate and nine healthy ones is not healthy.
  - **`le_dns_credentials`** — the DNS-01 credentials file that a
    certbot renewal names still exists. This is the exact scenario
    the runbook names: the token rotated, the file went, and nothing
    said so until the renewal failed 80 days later.

  The expiry is read from the **certificate itself**
  (`openssl x509 -enddate`), not from a file Sovereign wrote, so the
  answer is the certificate's rather than a claim about it. An
  expiry that *cannot* be read is a warning, not a pass — an unknown
  expiry is not a valid one.

  The basic level now runs **21 checks** (3 each for System, Binary,
  Storage, Runtime, Proxy, Secrets and Network). The count, the
  per-category shape and the check names are all asserted by tests,
  so the documentation cannot drift from the engine.

- **`sovereign-le` — Let's Encrypt for the system servers (V0.6
  §S2).** Caddy already does automatic TLS for the app fleet, but the
  *system* servers — the operator's own nginx vhosts and the
  phpMyAdmin vhost — need real Let's Encrypt certificates. The new
  crate is the certbot wrapper, and the CLI is
  `sovereign service le issue|renew|dns|timer`.

  The certbot argument construction is a **pure function**, so the
  exact argv is unit-tested rather than discovered in production: a
  wrong flag is how you end up with a certificate for the wrong
  domain, or a renewal that silently stops working. Every
  invocation is `certonly` and non-interactive — a run that prompts
  has nobody to answer it.

  `issue` does the whole job, in the order that matters: the ACME
  webroot and its nginx challenge block are set up (the challenge has
  to be fetchable *before* the certificate exists), certbot runs, the
  TLS material is written into the service's configuration, the
  renewal timer is registered and enabled, and the server is
  reloaded. A failed issuance never leaves a half-configured server
  behind.

  The **renewal timer** is `sovereign-le-renew.timer`:
  `OnCalendar=daily`, `Persistent=true` (a host that was powered off
  when the timer should have fired still renews), and
  `RandomizedDelaySec=3600` (a fleet does not hit the CA's rate
  limiter all at once). Its body calls
  `sovereign service le renew --all`, so the renewal goes through
  Sovereign's own path and the deploy hook fires.

  **DNS-01** (Cloudflare, Route 53) is supported for the wildcard
  certificates HTTP-01 cannot issue. The API token is written to a
  0600 file under `/etc/sovereign/le/` — never onto a command line,
  where every user on the host can see it in `ps`.

  `--staging` issues untrusted certificates against the staging
  endpoint, which has **no rate limit**. Let's Encrypt rate-limits
  issuance, so the staging path is the recommended first run, not an
  afterthought.

- **A phpMyAdmin vhost can now carry TLS.** A certificate on disk is
  not a certificate *in use*: without the TLS block in the vhost,
  nginx never loads it. The vhost records its own metadata (user,
  database, docroot, htpasswd path) as comments, and is re-rendered
  from that metadata when a certificate is issued — so the re-render
  cannot drift from the original and repoint the vhost at a
  different tenant's database.

  If the vhost update fails, `le issue` reports the failure. It does
  not claim success for a certificate that is sitting on disk unused.

- **The chatops mutating commands (V0.6 §S5).** The spec lists six
  commands that did not exist; all six are now shipped:
  `/app restart <app>`, `/service status|restart|install <kind>`,
  `/phpmyadmin link <app>`, and `/le issue <domain>`. Each mutating
  one goes through the same Approve/Cancel confirmation gate as the
  rest, and each is also reachable by natural language ("restart
  myapp", "service status nginx", "link phpmyadmin for shop",
  "issue a certificate for example.com").

  The chatops crate owns the *protocol* — the command, the
  confirmation, the rate limit, the audit trail — and the host
  capability is **injected** through a new `HostActions` port, so the
  library never calls apt, systemctl, nginx or certbot itself. The
  binary is the composition root that provides the real
  implementation. A daemon without host access gets a `HostActions`
  that explains itself rather than failing obscurely.

  The chatops `/le issue` command now goes through the same
  `sovereign-le` code the CLI uses, so a certificate issued from
  Telegram is installed exactly like one issued from the shell.

- **The mutating-command rate limit is now per *user* and it is
  persisted** (the spec's `chatops_rate_limit` table:
  `(user_id, mutating_count, window_start)`). The old limiter was
  in-memory and keyed by **chat id**, so one user with two bound
  phones had two budgets and a daemon restart cleared every counter.
  The limit is a privilege boundary — it is what stops one
  compromised phone from draining the fleet — so it must not be
  per-chat or reset by a restart. The refusal now says how long to
  wait ("Slow down… try again in about N min"), and a limiter
  failure **fails closed**.

- **`sovereign phpmyadmin` and `sovereign ftp`** (V0.6 §S5). The
  two pieces of the hosting control plane that let a tenant reach a
  database and a file share without a shell:
  - `phpmyadmin link <app> --user <email>` writes a **per-user** nginx
    vhost: its own htpasswd file, its own phpMyAdmin tree, and a
    `config.inc.php` scoped to **one** database. Two users never
    share a vhost, a document root, or a config — a password issued
    for one cannot unlock another tenant's database.
  - `ftp grant <app> --user <email>` creates a **chrooted** jail at
    `/var/lib/sovereign/ftp/<user>/<app>/` and issues a one-time
    password (24h by default). Only the hash is stored; the password
    is shown once. The password is hashed with `openssl passwd -6`
    and passed on **stdin**, so it never appears in `ps`.
  - `phpmyadmin status|unlink`, `ftp list|revoke` round it out.

  The rendering lives in `sovereign-systemd` (`php_vhost`, `ftp_jail`)
  as **pure functions**, so the security properties are unit-tested
  without a web server or an FTP server.

- **The coverage gate is real now.** The CI step was
  `continue-on-error: true` with no threshold, so the "80% line
  coverage on the storage adapter" gate (F3 definition of done) was
  decorative. The storage adapter is at **85.84% lines / 79.60%
  regions**, and CI now fails below 80%. The whole-workspace report
  (67.51% lines) is still an artifact rather than a gate: many CLI
  modules call Docker, apt and Caddy and cannot be unit-tested
  in-process, and a threshold nobody measures is a gate nobody
  trusts.

- **`cargo bench -p sovereign-storage-sqlite --bench state_transitions`.**
  The F3 definition of done asks for a per-transition budget; the
  bench did not exist. It is a plain binary (no criterion) that
  measures the deployment state-machine transition, prints the
  number, and **exits non-zero** if the 1-microsecond budget is
  blown — so it is a CI gate, not just a report. Measured: **2 ns**
  per transition.

- **Tests for the two crates that had none.**
  `sovereign-runtime-docker` (0 tests) now covers the port-mapping
  semantics — the logic that decides which host port a container is
  published on, which is what makes blue-green possible and what a
  wrong answer would silently break. `sovereign-proto` (0 tests) now
  round-trips the wire DTOs and asserts that no secret value can
  reach them.

- **`docs/security/`.** Four documents describing the trust models
  that the code actually implements: [`rbac-model.md`](./docs/security/rbac-model.md),
  [`chatops-model.md`](./docs/security/chatops-model.md),
  [`chatops-confirmation.md`](./docs/security/chatops-confirmation.md)
  and [`system-service-isolation.md`](./docs/security/system-service-isolation.md).
  Each one states what is *not* enforced as well as what is.

### Fixed

- **The SQLite store no longer fails to open a database that another
  connection has open.** Two bugs, both real on a production host
  where the CLI runs while the daemon holds the database:

  - **The pool gave up at the same moment SQLite did.** The pool's
    `acquire_timeout` and SQLite's `busy_timeout` were both 5
    seconds. They guard *different* things — the busy timeout is
    SQLite waiting for a **lock**, the acquire timeout is the pool
    waiting for a **connection slot** — so when they are equal the
    pool gives up at exactly the moment SQLite is still willing to
    wait, and a transient lock surfaces as "pool timed out while
    waiting for an open connection". The pool must be the *last* to
    give up: SQLite's timeout comes with a precise error message
    about what it was waiting for. The busy timeout is now 10s and
    the acquire timeout 30s, and a test asserts the relationship so
    they cannot drift again.

  - **`PRAGMA journal_mode = WAL` was issued on every open.** The
    journal mode is persisted in the file header, so a database the
    store has already opened is already in WAL mode — and asking
    for it again is *not* a no-op. The pragma needs a lock that
    cannot be granted by waiting, and **SQLite's busy handler is
    not invoked for a journal-mode change**, so a reopen of a file
    another pool still had open failed *immediately* with "database
    is locked". No amount of waiting helps, because waiting is
    exactly what the pragma refuses to do. The pragma is now only
    issued when the store creates the file — and an existing
    database keeps the mode it has, which is also the right thing to
    do with a database the store did not create.

  The symptom was an intermittent test failure that got harder to
  reproduce the busier the machine got, and it was reported as
  "the database is broken" when nothing was wrong with the database.

- **`sovereign doctor --fix` now fixes something.** The flag was
  parsed, the fixes were registered on the failing checks
  (`sqlite_enable_wal`, `master_key_repair_perms`) — and then
  **dropped on the floor**: the report recorded `has_fix: true` and
  discarded the fix itself, and the CLI printed "`--fix` is reserved
  for V1+". The runbook's alert→doctor handoff tells the on-call to
  apply the fix with exactly that command, so the playbook stopped
  working one step in.

  The doctor now runs the fixes, reports what was fixed and what
  failed, and **re-runs the checks afterwards** so the summary and
  the exit code describe the host *after* the fix. A fix that did not
  work is not a fix, and reporting the pre-fix state would hide that.
  A **destructive** fix is still never applied automatically — the
  doctor prints what it would do and the operator runs it themselves.

- **The operations runbook now tells the on-call to run commands that
  exist.** The 3am document sent the on-call to `sovereign certs
  renew`, `sovereign incident declare`, `sovereign doctor --level
  standard`, `sovereign doctor --fix=backup_run_now` and
  `sovereign rollback --confirm` — **none of which exist**. The
  on-call would have run them, gotten "unrecognized subcommand", and
  lost the minutes they needed.

  The certificate playbook now uses `sovereign service le certs |
  timer | renew | issue | dns set`; the doctor playbook uses
  `--level basic` (the level that actually ships) and the boolean
  `--explain` / `--fix` flags; the incident commands are marked
  **"Not built yet (V1)"** and the audit trail is given as the
  record instead.

  **And it cannot drift again:** a test parses the operator-facing
  documents' bash blocks and asserts that every command and every flag
  they mention exists in the CLI. A section that describes an unbuilt
  feature has to say **"Not built yet"** for its commands to be
  exempt — so the exemption is visible, not silent.

- **The Let's Encrypt adapter can now issue and renew.** The S1
  adapter installed the certbot package and nothing else; there was
  no way to ask it for a certificate. It now exposes `issue(domain,
  service)` and `renew(domain)`, delegating to the `sovereign-le`
  crate. They are *inherent* methods rather than trait methods:
  nginx has no certificate to issue, and adding them to
  `SystemServicePort` would have forced six unrelated adapters to
  grow a method they cannot honour.

- **The Telegram binding flow stores the code against the user's
  UUID, and the chatops RBAC check now reaches the use cases.** The
  rate limit moved from per-chat to per-user (see above), and the
  intent parser no longer turns "restart nginx service" into an
  *app* restart — a service and an app are different things, and the
  operator's intent has to survive the parse.

- **phpMyAdmin can now report itself as active.** The adapter
  probed `/etc/nginx/sites-enabled/phpmyadmin.conf` — a path nothing
  in the codebase ever wrote — so the service always showed
  `active=false` after an install. It now looks for the managed
  vhosts it actually writes (`sovereign-pma-<user>.conf`).

- **The vsftpd jail writer refuses to write a config that is not a
  jail.** vsftpd does not chroot by default, and a non-chrooted FTP
  user can walk out of its home and read `/etc/passwd`. The writer
  validates the config it is about to write and refuses one that
  lacks `chroot_local_user=YES` or `allow_writeable_chroot=YES`, and
  refuses a jail root that is a symlink or that escapes the jail
  base — the spec's "symlink-to-/etc/passwd" test, as an invariant
  rather than a one-off.

- **The notifier channel list had a non-deterministic order.**
  `ORDER BY created_at DESC` with no tiebreak, and `created_at` has
  one-second resolution — so two channels created in the same second
  came back in whatever order SQLite felt like. Now ordered by
  `rowid` (insertion order), the same fix the deployment ordering
  got.

- **`sovereign update` can now find, verify, and install a release.**
  The update path was broken end to end; every layer disagreed with
  the next:
  - **The manifest parser did not match the published manifest.** The
    parser expected `binaries: { <triple>: {...} }`; the release
    pipeline has always written `artifacts: [...]`. So
    `sovereign update check` failed with `ManifestParse` against
    every real release. The parser now matches the published shape,
    and a test pins it to the manifest the pipeline actually emits.
  - **The updater would have installed a tarball over the running
    binary.** The manifest's artifact URL points at the distribution
    tarball; `HttpUpdate::fetch` wrote the raw response bytes to the
    destination and the updater copied them over the executable — so
    the operator would have ended up with an archive where the
    binary should be. The release pipeline now publishes the **raw,
    cosign-signed binary** alongside the tarball, and the manifest
    carries it as `binary_url` / `binary_sha256`. The updater
    installs that.
  - **Every published URL was wrong.** The manifest and `install.sh`
    both built URLs under `{version}/` (`0.2.0`), but the CDN was
    keyed by the *tag* (`v0.2.0`). The mirror job now keys the CDN
    by the version, which is what every consumer expects.
  - **`install.sh` never verified a signature.** It looked for
    `${TARBALL}.cosign.bundle`; the pipeline writes
    `${TARBALL}.bundle`. The fetch always 404'd and the cosign check
    was silently skipped on every install.
  - **`sha256sums.txt` only ever held one architecture.** Each build
    target wrote the same filename, and the artifact merge left
    whichever was last. The per-target files are now concatenated, so
    `install.sh` can verify any target it supports.
  - `Version::as_str()` printed the major component twice, so
    `0.1.2` came out as `0.0.2` — the version in the update history
    and in the operator's terminal was wrong.

- **A broken update is now rolled back automatically.** `sovereign
  update apply` swapped the binary and exited 0 without ever running
  it. The new binary is now executed (`doctor --level basic`) and, if
  it does not come up healthy — wrong architecture, broken dynamic
  linking, incompatible with the host — the previous binary is
  restored and the command exits **2** (the spec's "the v0.1.0 binary
  is back, exit code 2"). A CI gate can now tell "the update was
  rolled back" (2) from "the update could not be fetched" (1).

- **The auto-rollback prober actually runs.** The `Prober` existed
  and was unit-tested, but **nothing in the binary ever started
  one** — the "continuous health check with automatic rollback"
  feature (F8b) did not run in production at all. The daemon now
  starts a `ProberSupervisor` that keeps one prober per app with a
  healthy deployment, and stops it when the app is archived.
  The supervisor is started **only** when the container runtime is
  real: a prober whose healthcheck always errors would count three
  "failures" and roll back every *healthy* app, so a daemon without
  a reachable Docker daemon runs without the prober and says so.
  The prober also resolves the port and health path from the app's
  registration rather than from a constant, so an app that listens
  on 8000 with `/healthz` is probed correctly.

- **A bound user's role now survives the trip into the use cases.**
  The use cases take `actor: &str` and re-derive the actor from it.
  The chatops path passed a flat `"chatops:user"`, which parsed as
  `Operator` — the V0 single-tenant operator with the **Owner's**
  full scope. A *Readonly* Telegram user could therefore deploy,
  roll back, and back up: the chatops RBAC check passed (the user
  has `ChatopsExec`) and then the use case saw the operator and
  granted everything. Actors now round-trip through an
  `actor:<id>:<role>` form that carries the role, and the chatops
  path passes the resolved actor.

- **`sovereign service install|remove|restart` is now
  authorized.** These mutate the **host** — they apt-install packages
  and manage systemd units — and they had no RBAC check at all, so
  any token could install system software. The gate now requires
  `service.install` / `service.remove` / `service.restart`
  respectively, and the audit trail records the resolved actor
  instead of the literal string `cli`.

- **`sovereign backup create --app <name>` no longer lies about what
  it captured.** The command snapshotted the *control-plane* state
  database for every app and recorded the row as `target: "sqlite"`,
  so `sovereign backup create --app postgres` reported **success**
  for a snapshot that contained no Postgres data — silent data loss
  with a green exit code. The `backup.target` column now says what
  was actually captured:
  - `state` — the whole control-plane database.
  - `app:<name>` — the Sovereign-managed state for that app (config,
    encrypted secrets, deployment history, audit trail). The output
    says exactly that, and says that no external database was
    dumped.
  - `postgres:<name>` — a real `pg_dump` of that app's PostgreSQL
    database.

  A new optional `database:` block in `app.yaml` declares the
  database:

  ```yaml
  database:
    type: postgres
    url_ref: DATABASE_URL   # the secret holding the connection URL
  ```

  With it, `sovereign backup create --app shop` runs
  `pg_dump --format=custom` against the database and records the
  dump. **Every failure is loud**: a missing `pg_dump`, a missing
  `DATABASE_URL` secret, an unparseable URL, or a failed dump all
  exit non-zero and say *"Nothing was backed up."* There is no path
  that reports success for a database that was not dumped. The
  password is passed through `PGPASSWORD`, never on the command
  line, so it does not show up in `ps`.

  `sovereign init --force` now **preserves** an existing `database:`
  block — the framework detector knows nothing about the app's
  infrastructure, and silently dropping the declaration would take
  the operator's ability to back that database up with it.

- **`sovereign backup create` works at all on a fresh install.** The
  backup directory was never created before the write, and
  `VACUUM INTO` does not create the directory it writes into, so
  every first backup failed with "unable to open database". The sink
  now prepares its directory first (`BackupSink::prepare`).

- **A chatops "Approve" button press can no longer bypass the
  confirmation.** When a callback query arrived with no pending
  confirmation, the poller built the action straight from the
  attacker-supplied `callback_data` and executed it. Anyone able to
  send a Telegram callback with `callback_data =
  "deploy:confirm:<app>"` could deploy, roll back, or back up
  without the operator ever being asked. An action is now taken only
  when a matching pending confirmation exists, and the callback data
  has to agree with it — a stale button from another message is
  refused rather than acted on.

- **The Telegram binding flow works end to end.**
  `sovereign chatops init` generated a 6-digit code, printed it, and
  threw it away — it was never persisted, so the bot's `/start
  <code>` could never match it and every binding attempt answered
  "Invalid or expired code". The code is now stored before it is
  printed. It is also stored against the user's **UUID** rather than
  their email: `poller::resolve_actor` parses the bound id as a
  `UserId` to look up the role for the RBAC check, so an email there
  failed the parse and every command came back "Unauthorized".
  `sovereign chatops init` now also refuses a user that does not
  exist.

- **The container port and health path are now plumbed through the
  system** (the single most impactful fix in this release). The
  `app` table had no `port` column and the deploy path hardcoded
  `8080` in three places, so:
  - `sovereign deploy --image=nginx:alpine` probed `127.0.0.1:8080/`
    while nginx listens on 80 — every canonical smoke-test deploy
    ended in `Failed` with exit code 4.
  - Every container bound the *same* fixed host port, so only one app
    could exist per host and the blue-green strategy (the old
    version stays up until the new one is healthy) was impossible.
  - `sovereign domain add` routed hostnames at a port nothing was
    listening on.

  Migration `0022_app_port.sql` adds `app.port` (the port the app
  listens on inside the container, from `app.yaml`) and
  `deployment.host_port` (the loopback port the runtime actually
  published it on). The runtime now picks an ephemeral host port per
  deployment, so two versions of the same app can be up at once, and
  every consumer — the health probe, the Caddy route, `sovereign
  domain add` — reads the one recorded number.
- **Rollback can succeed at all.** `start_rollback` passed the
  *image reference* as the HTTP request path, so the probe sent
  `GET nginx:alpine HTTP/1.1`, never got a 2xx, and **every**
  rollback failed and restored the original container. The probe now
  uses the app's registered `health_path` and published host port.
- **"Previous healthy deployment" is found by insertion order, not
  by timestamp.** `started_at` has one-second resolution, so two
  deploys inside the same second tied; the old `started_at <` query
  then skipped the earlier one entirely and the operator got "no
  previous healthy deployment" for an app that plainly had one. The
  same tie could name the *older* deployment as "current", so a
  rollback targeted the wrong version. Deployment ordering is now
  SQLite's monotonic `rowid` (insertion order) throughout.
- **`--dry-run` is honoured.** The flag was parsed and then ignored:
  `sovereign deploy --dry-run` performed a real deploy and
  `sovereign rollback <app> --dry-run` performed a real rollback. A
  dry run that mutates the host is worse than no dry run. The gate
  now lives in the dispatcher, so every mutating command is
  intercepted before its handler runs; read-only commands are
  unaffected.
- **`sovereign doctor` can report 0 issues on a healthy host.** Two
  independent defects made the Phase-0 definition of done
  unreachable:
  - The doctor derived the master-key path from the data dir, but
    `sovereign login` writes the key elsewhere (and honours
    `SOVEREIGN_MASTER_KEY_PATH`, which the doctor ignored), so
    `master_key_present` reported a hard `Fail` on a correctly
    provisioned host. The path is now passed in explicitly.
  - `master_key_decrypts` parsed the key file as a bare Bech32 age
    identity, but the current format is the passphrase-wrapped
    `AGE-SOVEREIGN-WRAPPED-V1` blob — so the check failed on every
    key `sovereign login` writes today. It now understands both
    formats and validates the wrapped header (magic + Argon2id
    parameters).
- **`sovereign login` honours `SOVEREIGN_MASTER_KEY_PATH`.** It
  ignored the override, so it wrote the key to one place while every
  reader looked in another: the operator got "wrong passphrase or
  corrupt wrapped key" on a key they had just created.
- **The doctor's exit code distinguishes warnings from failures.**
  Both used exit code 2, so a CI gate could not tell "the host has a
  warning" from "the host is broken" — and a healthy host that
  merely warned failed the build. The contract is now the documented
  one: 0 = all pass, 1 = any warn, 2 = any fail.

### Added

- **`sovereign notify`** — the notification-channel CLI is now
  reachable. `crates/sovereign/src/commands_notify.rs` (362 lines)
  existed but was never declared as a module, so it had never
  compiled and the 943 lines of tested channel adapters behind it
  (log, webhook, Slack, Discord, Telegram, email, PagerDuty,
  Opsgenie, Signal, ntfy) were unreachable from the binary. Adds
  `notify channel add|list|remove|test`, backed by the
  `notifier_channel` / `notifier_event` tables.

- **Argon2id KDF for the master key** (V0.5): the on-disk master
  key is now wrapped with Argon2id (m=64 MiB, t=3, p=1) +
  XChaCha20-Poly1305. Every command that touches the master key
  (`sovereign login`, `sovereign deploy`, `sovereign secret`,
  `sovereign backup`, etc.) reads the passphrase from
  `SOVEREIGN_PASSPHRASE` or prompts via stdin. The `LoginResult`
  JSON envelope echoes the KDF parameters so operators can audit
  what their unlock-time cost is. **Breaking change for V0.1.0
  bare-Bech32 master keys**: V0.5 refuses to read them with a
  clear migration error pointing at `sovereign login --migrate`.
- **`sovereign login --migrate` (V0.5)**: one-shot upgrade path
  for V0.1.0 bare-Bech32 master keys. Loads the V0.1.0 identity
  (no passphrase), generates a fresh V0.5 wrapped key with the
  new passphrase, re-encrypts every active secret under the new
  identity, and atomically swaps the master key file. Migration
  is safe to re-run: a partial migration leaves the V0.1.0 file
  intact and the half-re-encrypted secrets are picked up on the
  next run. The `secret` table's full-table `UNIQUE (app_id, key)`
  constraint is replaced with a partial unique index over the
  `active`/`rotating` statuses, so retired rows can repeat
  `(app_id, key)` and the migration can keep the audit trail.
- `sovereign init` (F4.6): framework detector + `app.yaml` writer
  for FastAPI / Next.js / Express / Go / Rails / Laravel / Astro
  / Static / Generic. Supports `--force`, `--output`, `--name`.
- `sovereign login` (F4.6): V0 single-tenant master-key
  init/load. Passphrase from `SOVEREIGN_PASSPHRASE` or stdin;
  `--no-input` requires the env var. Prints the Bech32 public
  key on success.
- `sovereign update check|apply|rollback|history` (F10): manifest
  resolution, SHA-256 + cosign verification, atomic swap, and a
  per-deployment rollback path that uses the recorded SHA-256.
- `sovereign doctor --level basic` (F9): 18 checks across 6
  categories. Non-Linux checks default to Skip.
- `sovereign backup create|list|verify|restore` (F8a): VACUUM
  INTO snapshot, size sanity check, integrity verify on a fresh
  pool, atomic restore to a destination path.
- `sovereign-secret set|list|rotate` (F7): age (X25519)
  envelope-encrypted secret store with master-key bootstrap.
- `sovereign domain add|list` (F6): Caddy auto-TLS, route
  stability by host hash, `--app` selector.
- Auto-rollback prober (F8b): threshold-based, one rollback
  per prober lifetime, reuses `rollback::start_rollback`.
- `crates/sovereign-doctor/`: 18-check V0 basic-level doctor.
- `crates/sovereign-update/`: `HttpUpdate` (reqwest) + `MockUpdate`
  (tests) for the F10 self-update port.
- `crates/sovereign-backup/`: `FileBackupSink` adapter.
- Hetzner CX22 verification recipe + paste-and-run script
  ([`docs/operations/cx22-verify.md`](./docs/operations/cx22-verify.md),
  [`scripts/cx22-quickstart.sh`](./scripts/cx22-quickstart.sh)).
- Local distro verification script
  ([`scripts/verify-distros.sh`](./scripts/verify-distros.sh)):
  runs the musl binary in `ubuntu:22.04`, `debian:12`,
  `alpine:3.20`.
- GitHub release pipeline
  ([`.github/workflows/release.yml`](./.github/workflows/release.yml)):
  tag-triggered musl build (x86_64 + aarch64), cosign keyless
  signing, CycloneDX SBOM, manifest.json, GitHub release,
  CDN mirror.
- CI workflow
  ([`.github/workflows/ci.yml`](./.github/workflows/ci.yml)):
  fmt + clippy + deny + audit + test + musl build + distro
  verify.

### Changed

- CLI: `sovereign init` and `sovereign login` are no longer
  F2 stubs; they are the V0 single-tenant bootstrap.
- `Framework` clap enum gained `Express` and `Generic`.
- Install script: the "what next" message now mentions
  `sovereign login`.

### Fixed

- F10 `Version::as_str()` formatting bug (cosmetic; ordering
  is correct).
- F8b test fixture `NewApp.config_yaml` is now set in the
  storage-layer test so the non-empty validation passes.

## [v0.1.0] - 2026-06-06

Initial Phase 0 release. See the README for the feature list
and `docs/phase-00-mvp.md` for the spec this release implements.
The first tagged release will be cut by the operator after the
Show HN post is drafted; the tag-triggered release workflow
([`.github/workflows/release.yml`](./.github/workflows/release.yml))
runs the build, sign, SBOM, and CDN mirror jobs in that order.

[unreleased]: https://github.com/sovereignruntime/sovereign/compare/v0.1.0...HEAD
[v0.1.0]: https://github.com/sovereignruntime/sovereign/releases/tag/v0.1.0

## P10 — Durable workload ownership and reconciliation foundation

- Added migration `0043_runtime_workload.sql` for authoritative desired/observed workload state, immutable workload specification bytes and digest, stable cgroup identity, generation, host assignment, runtime observation, and expiring reconciliation lease.
- Added SQLite registry operations to create intent before kernel side effects, read records, CAS desired-state generations, claim/steal expired leases with monotonically increasing fencing tokens, commit observations only under the current unexpired fence, and release only the matching lease.
- Added integration tests for initial unknown state, exclusive lease acquisition, expiry/fence advancement, stale-owner rejection, generation CAS, digest verification, and unsafe cgroup names.
- P10 remains incomplete: no persistent workload process launch, host-wide scheduler, cgroup adoption, restart policy loop, or crash-recovery reconciler is enabled by this increment.


## 2026-11-21 — P11 Fleet security increment 02

- Added durable result data to finished command markers.
- Added startup reconciliation with `GET /commands/{id}` before retrying an
  acknowledgement, preventing duplicate ack writes after lost responses and
  preserving ambiguous outcomes without re-execution.
- Made UUID/filename consistency and unknown marker phases fail closed.
- Added `sovereign agent undrain` with private regular-file and symlink checks.
- Removed fabricated remote log success; `LOG_FETCH` remains explicitly
  unavailable pending real executor integration.
- Revoked bearer credentials before cloud instance destruction during server
  removal, after verifying the server is drained or unreachable.
- Added P11 regression/static checks and updated the Phase 11 qualification
  record. Rust compilation and live fleet qualification remain outstanding.

- Drain and undrain now verify queued-command expiry before reporting success;
  only pending commands are expired, while dispatched commands remain ackable.
- Server removal expires queued commands after revoking credentials and before
  cloud destruction.

- Server removal now refuses to revoke credentials or destroy infrastructure
  while any dispatched command remains unsettled; only after in-flight
  acknowledgements settle does it revoke the agent credential.


## 2026-11-21 — P11 typed worker RuntimePort executor

- Added a typed worker executor connected to the configured Docker/Podman
  `RuntimePort`; runtime connection is re-established for each command.
- Enabled UUID-addressed `app.describe`, bounded non-following `log.fetch`, and
  verified/idempotent `app.stop` operations.
- Derived container names only through the shared canonical naming function;
  command payloads reject unknown fields, arbitrary container IDs, shell argv,
  and host paths.
- Bounded command parameters to 16 KiB, log tails to 500 lines, individual log
  lines to 16 KiB, aggregate returned log content to 256 KiB, and stop timeouts
  to 1–300 seconds.
- Stop inspects before and after the effect, does not repeat an already-stopped
  operation, and only acknowledges after runtime readback confirms `running=false`.
- Normalized remote deploy/rollback command kind values to the durable protocol
  constants; the agent still rejects them until end-to-end deploy/rollback
  orchestration and compensation are implemented.
- Added executor unit tests for supported and rejected command types, bounds,
  canonical naming, and stop idempotency. Cargo tests could not be executed in
  this environment because the Rust toolchain is unavailable.

## 2026-11-21 — P11 remote operator operations and delivery recovery

- Added `sovereign server logs` and `sovereign server stop` producers backed by
  ordinary durable, fenced jobs and the `LOG_FETCH` / `APP_STOP` worker command
  handlers.
- Bound remote operations to an explicitly healthy Agent/Canary host and a
  healthy deployment whose app identity and originating job's target host
  match; missing ownership evidence is rejected.
- Added migration `0048_agent_command_delivery_lease.sql`; the poll endpoint
  can redeliver a dispatched command after a 30-second lease expires while
  preserving the original command UUID and fence.
- Terminal acknowledgements clear the delivery lease. SQLite integration and
  SQL contract exercises cover lease expiry, same-ID redelivery and poller CAS.
- Agent execution markers now use exclusive creation so a redelivered command
  cannot overwrite its existing receipt or cross the local execution boundary
  twice; unsafe/mismatched markers fail closed.
- Remote operation handlers renew their engine job lease while waiting; a
  stale/absent/uncertain renewal after enqueue parks the operation as ambiguous
  rather than continuing under a potentially lost fence.
- P11 remains incomplete: Rust compilation and tests, runtime two-host
  qualification, agent state-volume-loss recovery, full deploy/rollback, and
  operator-facing app inspection remain acceptance work.


## P11.21 — Caddy configuration ownership and generation fencing (Slice 17)

- All Caddy route mutation requests now use the root `/config/` ETag in `If-Match`; HTTP 412 is surfaced as a conflict instead of silently overwriting a concurrent writer.
- `apply_candidate` is now a single atomic `PATCH` of the `srv0` server object, rather than a sequence of independently visible route edits. It preserves unowned routes and rejects host collisions.
- Persisted route generation and canonical route-set digest in Caddy server `@id` metadata. Lower generations and same-generation/different-intent updates are rejected; same-generation/same-intent retries are idempotent.
- All successful direct add/remove operations are checked with active-config readback. The route census now parses actual array-shaped Caddy API responses as well as legacy object-shaped fixtures.
- Added tests for actual route-array census, generation marker parsing/fencing, order-independent intent digests, preservation of unowned routes, and refusal to overwrite foreign host collisions.
- Remote candidate generation remains read-only; no remote route activation or deployment promotion is enabled.

## P11.22 — Cross-engine proxy ownership parity (Slice 18)

- Closed the Nginx route mutation bypass: legacy `add_route` / `remove_route`
  are restricted to bootstrap generation zero and fail after the durable
  reconciler writes a positive generation.
- Added a per-config-directory `.vhosts.lock` kernel `flock` shared by add,
  remove, full candidate apply and reload. Lock files use no-follow exclusive
  open, exact owner-only mode, single-link validation and a service-owned,
  non-group/world-writable directory. Enabled the Nix `user` feature required
  for the effective-UID ownership checks.
- Added strict Nginx provenance parsing: live files must be regular,
  non-symlink, service-owned Sovereign output with matching body SHA-256,
  generation and route count. External or corrupted text fails closed.
- Added monotonic generation CAS: stale generations reject, identical
  same-generation retries are idempotent, and same-generation divergent
  content conflicts.
- Fixed candidate validation to test the exact staged bytes inside a
  standalone `events` / `http` config. Removed the ineffective
  `NGINX_SOVEREIGN_CANDIDATE` environment-variable approach.
- Candidate staging uses exclusive private files, file sync and directory
  sync. A failed post-publish reload attempts exact prior-file restoration
  and a second reload; restore failure is reported explicitly.
- `inspect` and `reload` now honor the same file provenance boundary. Generated config also carries a loopback-only active-generation endpoint on reserved port 20190; `inspect` and candidate apply require a loaded worker response matching generation, route-body SHA-256 and route count, rather than trusting `nginx -s reload` signal delivery or disk readback alone. Old generated files remain parseable for a generation-increment migration but cannot be credited active until a probe-enabled generation loads.
- Added Rust regression tests for provenance, generation fencing, lock
  exclusion, bootstrap takeover and failed-reload restoration, plus a source
  contract verifier integrated into the P11 gate. The verifier now checks active worker-generation probe wiring and reserved-port policy.
- At the P11.22 baseline, remote Nginx upstream candidate generation remained
  unsupported; P11.23 adds read-only candidate rendering, while activation
  remains unsupported. Rust compilation/tests, live Nginx reload,
  multi-process stress, crash and filesystem durability qualification remain
  outstanding.

### Slice 18 follow-up hardening

- Bound Nginx active-generation readback to the actual listener process: the adapter resolves and validates a root-owned, non-group/world-writable Nginx executable, maps the loopback listener through `/proc/net/tcp` to a unique socket inode, and requires that inode to be held by the expected executable. The inode is rechecked after the bounded HTTP request.
- Serialized `inspect()` under the same cross-process `flock` used by writers, preventing a file/probe observation race during candidate publication and reload.
- Tightened the probe HTTP parser: loopback-only destination, bounded connect/write/read, exact HTTP/1.1 200, one exact Content-Length, JSON content type, no transfer-encoding, strict JSON fields and SHA-256 validation.
- Extended Nginx executable attestation to every canonical parent directory: each must be a non-symlink root-owned directory and not group/world writable; the executable itself must be executable and must not carry set-id bits. Duplicate Content-Type headers are rejected, and /proc socket-owner regression tests are Linux-gated.
- Nginx `inspect()` now takes a shared configuration `flock`: concurrent readers can proceed together while every route mutation/reload remains exclusive. Added regression coverage showing shared readers coexist and block writers.


## P11.25c — Job-fenced agent command delivery (Slice 23)

- Agent command claiming now requires the command's job to remain in a
  lease-holding state (`running` or `inspecting`) and the command fencing token
  to equal the job's current fencing token while its lease remains unexpired.
- The current-job-fence predicate is checked both during due-command selection
  and again in the conditional row update inside the same SQLite write
  transaction. This prevents an expired/pending command from an earlier job
  attempt from reaching an agent after the job has been reclaimed.
- Added a regression scenario that leaves an old-fence image-pull command
  pending, reclaims the job, proves the stale command is not delivered, and
  proves a command under the new current fence is deliverable.
- This closes a command-dispatch fencing gap; it does not yet enable
  `deploy.remote` saga orchestration or prove an in-flight effect can be
  cancelled after delivery. Rust compile/test and live-agent qualification
  remain required.


## P11.25d — Immutable deployment identity and durable step receipts (Slice 24)

- Separated schema-v2 immutable `deployment_fence` from the mutable job-attempt
  `fencing_token`. The agent continues to validate the command's positive
  attempt fence but no longer equates it with the stable deployment identity.
- Preserved schema-v1 compatibility and backfilled existing saga rows from
  their original job fence before applying the identity-fence immutability
  trigger. The saga transition guard is restored after the one-time backfill.
- Added an append-only `remote_deployment_step_receipt` table binding app,
  deployment, server, deployment fence, spec digest, step key, command kind,
  parameter digest, first acknowledged command, job attempt and result digest.
- Receipt storage verifies the live job lease and exact acknowledged command
  (including server, job, attempt fence, step key, operation kind, parameters
  and parsed result) in one SQLite write transaction. Database triggers repeat
  the essential lease, deployment-job, command and identity checks.
- Added cross-attempt semantic receipt reuse: a new command ID under a reclaimed
  job fence may reuse the original receipt only when the stable step identity,
  parameters and result match exactly; conflicting results are rejected.
- Replaced wildcard saga and receipt SQLx row projections with explicit
  model-ordered column lists. This prevents migration 0052's appended identity
  column from changing positional `FromRow` mapping for existing saga readers.
- Kept `deploy.remote` fail-closed. The worker receipt plumbing is not yet wired
  into saga progression, and this slice does not enable remote side effects,
  proxy promotion, rollback or production deployment.
- Added migration/source verification for legacy fence backfill, identity
  separation, live-lease receipt gating, wrong-step rejection and append-only
  receipt retention. Rust compile/test/clippy and live-agent qualification
  remain pending because the toolchain is absent in the current environment.

## P11.25e — Frozen remote runtime policy and fail-closed Docker networks

- Added schema-v3 deployment runtime policy snapshots for CPU, memory, PID,
  network, ports, user namespace and read-only-root controls; policy is included
  in the canonical deployment specification digest and restored into the
  worker's `ContainerSpec.isolation`.
- Kept host mounts out of the wire schema and retained an explicit blocker until
  recipient/path authorization is implemented. Requires the service port to be
  explicitly authorized by the app `PortPolicy` before any schema-v3 worker step;
  control-plane preflight parks the same condition. Rejects remote egress
  allowlists until the Docker adapter can enforce and read back host firewall rules.
- Hardened Docker per-app networks: full AppId names, exact Sovereign/app
  ownership labels, mandatory `Internal: true` readback, and post-create
  verification. Removed the fail-open fallback to Docker's default `bridge`.
- Kept deployment command dispatch disabled. Rust compilation and live Docker,
  mTLS, rollback and multi-host qualification are still required.


## P11.28e — Journal-backed remote proxy coordinator groundwork

- Added `RemoteProxyCoordinator` with durable intent-before-dispatch ordering, fenced journal claims, host prepare inspection, encrypted snapshot handoff, prepared-receipt persistence, commit reconciliation, and restart recovery for `Intent`/`Prepared` rows.
- A host operation already prepared before a coordinator crash can be pinned only when the host controller exports the exact prior config bytes; otherwise the row is left recoverable and the coordinator fails closed.
- Commit re-authenticates the journal-bound rollback snapshot, requires exact prepared-receipt continuity, and writes a terminal journal phase only after validating a terminal host receipt and independent worker readback.
- Added compensation from a still-`Prepared` journal row when the host proves the candidate is active; compensation uses the authenticated prior snapshot, generation CAS, exact restored receipt, and independent prior-route/absence readback. Post-terminal rollback remains a separate compensating-transaction requirement because terminal journal rows are immutable.
- Added coordinator source-contract checks and unit tests for snapshot identity binding and restored readback substitution. Concrete Caddy/Nginx host controllers, mTLS transport, production key management, actual daemon composition, post-commit compensation, Rust qualification and live runtime tests remain pending. Public promotion remains disabled.


## P11.28g — Private mTLS activation listener and authenticated coordinator dispatch

- Added `sovereign-proxy-activation-server` with a private/loopback-only listener, mandatory Rustls client authentication, fixed ALPN, no session resumption/tickets/early data, bounded one-request framing and bounded concurrency/timeouts.
- Added a trust-generation-scoped peer identity/revocation resolver port. The listener computes the leaf SHA-256 fingerprint from TLS DER and never accepts peer identity from request JSON.
- Added monotonic TLS trust-generation replacement; failed higher-generation material reload leaves accepts suspended and suspension cannot reset the highest accepted generation. Each active connection holds a generation read lease through dispatch so trust rotation linearizes around in-flight operations.
- Added explicit deadlines around identity/revocation resolution, durable replay claim and TLS shutdown, so listener drain is bounded even when those dependencies or peers stall.
- Added a typed core activation dispatch port and `RemoteProxyCoordinator` dispatch for Prepare, Inspect, Commit, Readback and Restore. The server validates complete transaction receipt identity, receipt/journal phase consistency and full readback target identity before returning it.
- Declared the activation-server crate's direct `uuid` dependency and included it in the lockfile dependency closure.
- Kept Slice 33 gateway resolver, protected HMAC key provider, concrete Caddy/Nginx remote host controllers, Rust/runtime qualification and public traffic promotion pending. This remains Slice 26-derived; no Slice 33 integration is claimed.

## P11.28i — production CA trust and host composition

- Added a bounded DER trust-bundle builder that creates the Rustls WebPKI client verifier from explicit roots and CRLs, rejects duplicate/malformed/oversized input, hashes the canonical CA/CRL set, and requires mandatory client authentication, full non-root-chain revocation checks, known revocation status and unexpired CRLs.
- Added migration 0057 and `RemoteProxyTrustGenerationPort`/SQLite adapter for an audited, monotonic CA/CRL generation high-water mark. Startup must match the persisted generation and digest; reload validates the complete TLS certificate/private-key pair before advancing durable state and swaps the acceptor under one write lease.
- Changed host composition to load the activation listener's TLS private key from an encrypted Sovereign secret identified by `SecretId`. The secret must use the exact server-key name and be Active; ciphertext and DER size are bounded, decryption uses `SecretsPort`, and plaintext bytes are held in a zeroizing buffer.
- Added test-only DER CA, CRL and PKCS#8 key fixtures. The CRL signature and long `nextUpdate` are checked through OpenSSL by the 28i verifier; no production private key is included.
- Documented that SQLite high-water state is not resistant to privileged database-backup rollback; a protected remote/hardware monotonic anchor remains future work.
- Kept the Slice 33/P11.27b gateway integration, concrete Caddy/Nginx remote host controllers, live Rustls/SecretsPort qualification, external rollback anchor and public traffic promotion pending. This is a Slice 26-derived source increment, not an integrated public activation release.

## P12 — Cloud providers: credential, capability and provisioning hardening

- Encrypted and audited cloud credential lifecycle; provider credentials are
  resolved through `SecretString`, and vault decryption errors fail closed.
- Made provider capability declarations truthful; bare-metal is explicitly a
  recorder and unsupported providers no longer advertise fake create, pricing
  or SSH-key success.
- Hardened Hetzner VM creation around numeric SSH-key IDs and a stable server
  ownership label; reconciles SSH-key creation by exact public-key material.
- Added job-backed server provisioning with stable per-server Ed25519 keys,
  ambiguous-create non-reissuance, bounded readiness checks, real provider ID/IP
  registration and deterministic retry-safe enrollment credentials.
- Durable job results retain only vault-encrypted enrollment token bytes;
  explicit `job wait` decrypts them for operator delivery and status output
  redacts the stored ciphertext.
- Checkpointed the provider SSH-key ID before VM creation; retried runs reuse
  the ID, ambiguous key-upload outcomes park for operator reconciliation, and
  recovery inspection does not reissue the mutating SSH-key upload.
- Teardown waits for the asynchronous Hetzner delete action and preserves local
  credentials when external deletion is uncertain or fails.
- Added P12 source and SQLite verifiers plus an explicit qualification record.
  Rust compilation/tests and live Hetzner qualification remain outstanding.

## P15 — Preview environments

- Added the preview lifecycle model, app-kind isolation, DNS naming grammar,
  verified inherited-domain routing, and a unique active-branch constraint.
- Added per-preview secret consent, structured failure persistence, desired vs.
  built commit tracking, atomic capacity admission, TTL guards, and teardown-wins
  compare-and-set transitions. Failed previews retain capacity until teardown;
  destroying previews release the logical slot while cleanup runs.
- Added convergent `preview.up` / `preview.down` handlers using the shared deploy
  use case, branch-specific Git checkout, exact commit verification, private
  temporary build contexts, path/symlink escape rejection, and digest-qualified
  OCI image references. Missing Git/build capability fails closed.
- Added signed GitHub PR lifecycle handling, repository/base-branch authorization,
  delivery ID + raw-body hash binding, retryable incomplete inbox deliveries,
  stable idempotency keys, and teardown precedence over later synchronize events.
- Added preview CLI policy/create/list/destroy commands, canonical dry-run
  requests, 15-minute bounded reaping, OpenAPI schemas and operator docs.
- Added P15 source/SQLite verification and lifecycle regression tests. Rust
  compilation and live GitHub/OCI/Docker/proxy/daemon qualification remain open.

## 2026-11-25 — P21 end-to-end hardening continuation

- Added a session-aware command execution authorization endpoint that rechecks the exact agent instance epoch, command dispatch state, job fencing token, and unexpired leases in one SQLite statement immediately before an agent side effect. Kept the general command inspection endpoint unchanged for crash recovery.
- Added a private, durable per-job attempt high-water record to the agent. It is identity-bound, owner/mode checked, atomically persisted, and rejects stale attempts after agent restart. This is explicitly not a cluster-wide resource fence; P21.05 remains open until the shared rqlite token is wired into dispatch and effect targets.
- Tightened migration and restore epoch changes to compare-and-swap updates with overflow and returned-epoch checks; both post-boot paths now reject foreign-key violations.
- Removed the unused Linearizable transport helper. HA correctness paths expose only Strong reads while read replicas may be present; Strong remains reserved for low-volume safety checks pending a measured read policy.
- Hardened backup files with private create-once permissions and Content-Length enforcement. Documented that reqwest 0.12 cannot inspect rqlite's `X-Stream-Error` response trailer; trailer verification is a remaining G6 blocker.
- Expanded P21 static source-contract verification to 90 checks at the first hardening checkpoint. Subsequent migration-freeze work raised the gate to 97 checks. Rust compilation/tests and live three-node qualification remain unavailable in this environment.

- Added a cross-process HA migration freeze guard: file-backed `SqliteState`
  instances hold a shared lock for their lifetime; migration preparation takes
  an exclusive lock, publishes a durable freeze marker, and blocks guarded
  restarts. Added freeze inspection and explicit freeze-ID-bound audited thaw.
  Direct SQLx pools, `from_pool` file databases and external writers remain
  outside this guard and still require operator freeze controls.
- Added migration-lock contention, shared-lease and freeze/thaw source tests;
  expanded the P21 static verifier to 97 checks. Rust tests remain unexecuted
  because no Rust toolchain is available in this environment.

## 2026-11-25 — P22 air-gapped installation source increment

- Added a deterministic air-gap release builder that consumes prebuilt
  architecture-checked Sovereign and pinned Caddy executables, constructs a
  relocatable filesystem payload and Debian package, and signs release
  checksums and the offline installer with an Ed25519 keypair.
- Added a target-side offline installer that verifies the detached installer
  signature (operator step), signed outer checksum manifest, every release
  artifact and the inner payload inventory before extraction. Archive absolute
  paths, traversal and special files are rejected. Existing configuration is
  preserved as `.dist` defaults are emitted.
- Bundled Caddy 2.11.9 through a connected-builder-only downloader pinned to the
  official checksum-list digest. The target host does not fetch Caddy.
- Added Sovereign/Caddy systemd units with hardening and public egress deny
  rules plus explicit private-site allowances. Removed a hard Docker service
  dependency; local Docker/Podman remains an optional container runtime.
- Added optional signed Docker-save/OCI image archives, local `docker load` /
  `podman load`, offline installation documentation, an RPM spec template,
  static checks, a signed-kit integration/tamper test, and a runtime systemd
  egress qualification script.
- Local P22 static verification passed 62/62. The signed-kit test passed
  ELF/version validation, Ed25519 signature verification, SHA-256 validation,
  Debian package construction, staging installation, image-archive inclusion,
  payload tamper rejection and path-traversal rejection.
- The system installer and Debian/RPM install hooks validate the installed
  Caddyfile as the service identity and validate systemd units before daemon
  reload. The RPM template also checks the payload architecture; its generation
  remains unexecuted without `rpmbuild`.
- Added explicit offline utility dependencies for Debian and RPM packaging so
  verification does not implicitly rely on a connected package mirror.
- Both units passed `systemd-analyze verify` using temporary executable fixtures.
- CI now validates the real pinned Caddy binary against the bundled Caddyfile
  and runs the signed install in a `docker --network none` sandbox. This CI job
  and disconnected-VM G7 qualification have not run in this environment.
- Rust build, real Caddy startup, runtime cgroup-BPF egress enforcement, RPM
  generation and disconnected-VM qualification remain pending.

## 2026-11-26 — P23 OPA/Rego policy engine source increment

- Added an in-process Rego evaluator crate pinned to Regorus 0.15.0 with
  default features disabled; only the `std` and `regex` groups are enabled.
  Evaluation uses bounded JSON input, bounded custom policy packs, a 150 ms
  execution limit and deterministic policy/input SHA-256 evidence.
- Added baseline, cost, compliance and four database-migration policy packs,
  plus the durable `policy_pack` and `policy_evaluation` schema.
- Added `sovereign policy check/install/list/enable/disable/templates` and
  audited enablement/install actions. The mandatory baseline pack cannot be
  disabled through the CLI.
- Wired preflight and worker-side enforcement for local and remote deploys.
  DENY cannot be overridden. WARN requires `--policy-warn-allow`; the
  override is durable in the job parameters and evaluation/audit records.
- Added root-owned static-key Cosign verification and require immutable
  `@sha256:` OCI references. The verifier avoids shell execution, clears
  inherited environment, applies a timeout and drains output through bounded
  readers.
- Added policy input schema and migration-safety operator documentation.
- Production encryption evidence, Git migration inventory/row-count facts,
  cost metrics, bucket config-change enforcement and native artifact
  signature verification remain integration gaps. The deploy adapter fails
  closed where evidence is required.
- `Cargo.lock` requires regeneration for Regorus 0.15.0. No Rust toolchain
  was available in this runtime, so workspace build, tests, Clippy and locked
  CI were not executed; this source increment is not production-qualified.

- Aligned deploy policy facts with the canonical strict `database.type` and
  `database.pool.lock_timeout` app manifest; added direct mapper regression
  tests and retained legacy `db.engine` compatibility. Advanced DR import,
  pre-migration snapshot and migration-lint schema heads to 0062, and wired
  P23 static verification into the main CI quality job. The P23 source
  verifier now passes 100/100; Cargo lock regeneration and Rust execution
  remain pending.


## 2026-11-29 — P23.01–P23.08 evidence, integration and qualification continuation

- Added the root-managed Ed25519 policy-evidence trust boundary for encryption
  and cost facts, binding envelopes to app/environment/resource identity and
  bounded expiry. Added billing-period start/end and observed-time validation;
  production cost policy consumes only verified, current-window evidence.
- Added the offline evidence signing utility and executed its integration suite: 
  11/11 passed, including signature verification, payload tamper, expiry,
  invalid schema/context, overwrite rejection and stale billing-window cases.
  This utility signs supplied evidence; it does not collect authoritative KMS,
  cloud or billing telemetry.
- Added bounded Git release inventory and migration SQL analysis with future
  release expand/backfill matching, symlink/unreadable-entry rejection,
  destructive SQL classification and fail-closed ambiguous table handling.
  PostgreSQL table statistics are queried with freshness and bounded-time gates;
  ambiguous unqualified table names are rejected.
- Added the reusable `authorize_bucket_change` pre-side-effect policy API,
  durable decision/audit recording and `sovereign policy check-bucket`. The
  repository has no object-storage mutator; provider-side bucket mutation
  integration remains pending and is not represented as complete.
- Added signed OCI digest and native `.sov` verification paths. Native signature
  sidecars are opened without following symlinks and copied to a private
  snapshot before verification; artifact bytes are streamed while hashing.
  Live Cosign and compiled service-identity execution were not available here.
- Added PostgreSQL service and Cosign registry/native-blob CI jobs, integrated
  P23 static checks into CI and expanded the static verifier to 130/130 checks.
- Local verification on 2026-11-29: P23 static 130/130; evidence signer
  11/11; P23 Python syntax, shell syntax, three TOML manifests and CI YAML
  parsing passed. Fifteen P12–P22 regression/contract commands exited 0; the
  exact log is `artifacts/p23/cross-phase-verification.log`.
- P23.01 remains build-blocked: `Cargo.lock` does not contain Regorus 0.15.0.
  Cargo/rustc/rustfmt, Docker/Podman, PostgreSQL client/server, Cosign, OPA and
  external network resolution are unavailable in this environment. Lockfile
  regeneration, Rust build/tests/Clippy, PostgreSQL and Cosign jobs, trusted
  cloud attestors/collectors, provider bucket mutation wiring and compiled
  service-identity DENY/WARN qualification remain explicit production gates.
