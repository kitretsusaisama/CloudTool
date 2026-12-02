# P11 — End-to-End Completion Program

**Baseline:** P11.25f receipt-gated saga transitions (Slice 26, 2026-11-22)  
**Decision:** Incomplete; remote deployment and remote traffic promotion remain disabled.  
**Objective:** Complete fleet enrollment, safe remote execution, traffic promotion, rollback, recovery, and production qualification as one observable lifecycle.

## Non-negotiable completion definition

P11 is complete only when a real enrolled Linux agent can receive one durable deployment intent, resolve and run the exact immutable image, prove the exact container identity and application health, prepare and commit a remote authenticated proxy route, verify external reachability, and recover or compensate correctly across crashes, partitions, duplicate delivery, host reboot, and control-plane restart. A deployment is not successful merely because a worker acknowledged a command, a container is running, or a proxy accepted configuration.

The full path is:

1. Operator submits a deployment targeted to one enrolled server.
2. Control plane persists deployment and immutable secret-free saga intent.
3. Agent receives a session-fenced, durable, step-specific command.
4. Runtime pulls and resolves the image to a trusted immutable digest.
5. Runtime creates a deterministic, label-bound container and reports exact ID/host-port identity.
6. Runtime starts the exact container and performs a bounded application health probe.
7. Control plane resolves a trusted host identity descriptor and builds the selected proxy engine candidate.
8. Proxy prepare/commit uses a monotonic generation and an idempotent operation key; the previous route remains active until commit.
9. Proxy readback, host-side receipt, mTLS authorization and independent external probe bind the active route to the target deployment.
10. Saga commits only after every receipt is validated and durably recorded.
11. Any failure selects forward recovery, verified compensation, or explicit operator hold; no unknown external effect is blindly replayed.

## Work packages

| Slice | Required implementation | Exit evidence |
|---|---|---|
| P11.24 | Runtime identity observation and managed ownership labels | Exact container ID/name/image/state, every host IP/port binding and labels; not-found distinct from daemon errors |
| P11.25 | Step-specific idempotent remote deploy executor | Partially implemented: P11.25a step identities, P11.25b typed pull/create/start/health handlers, P11.25c current-job-fence dispatch filtering, P11.25d immutable deployment identity and receipts, P11.25e frozen runtime policy and fail-closed Docker networks, and P11.25f receipt-gated saga transitions; saga dispatch and cross-restart reconciliation remain pending |
| P11.26 | Authoritative fleet identity and certificate lifecycle | Agent server cert, trust bundle, identity generation, rotation and revocation are DB-backed and independently verified |
| P11.27 | Agent-side mTLS upstream gateway | Authenticated proxy connection, deployment-bound forwarding, bounded loopback target, revocation and no open arbitrary forward proxy |
| P11.28 | Remote proxy prepare/commit/readback | **P11.28a–28j groundwork:** engine-bound transaction/candidate contract, SQLite operation journal with fenced leases/recovery, encrypted host-local rollback snapshots, cross-process `flock` snapshot-to-journal handoff, journal-backed coordinator, peer-bound HMAC/replay protection, private Rustls mTLS RPC listener, bounded one-request framing, monotonic server-scoped trust generations, registry-backed SPIFFE URI SAN/fingerprint/revocation resolver, durable host certificate enrollment, encrypted HMAC keyring with bounded rotation and key-ID tombstones, and engine-specific non-mutating syntax preflight. Caddy validates a complete proposed JSON config with the exact process executable; Nginx validates its generated mTLS snippet using the configured binary while checking the active worker generation. The available source remains Slice 26-derived: Slice 33 gateway merge, actual remote Caddy/Nginx prepare/commit/inspect/readback/restore controllers, durable host-side operation execution, post-terminal compensation, authoritative retained-reference GC, Rust/multi-host qualification and public traffic activation remain pending |
| P11.29 | Deployment saga orchestration | Image/container/health/proxy receipts validated at each transition; promotions enabled only after receipt checks |
| P11.30 | Verified compensation and remote rollback | Exact container stop/remove/absence; route restore/readback; previous deployment health verified |
| P11.31 | Crash-safe recovery and operator inspection | Every ambiguous command/saga/route can be inspected and reconciled without blind replay |
| P11.32 | Drain/decommission and lifecycle closure | Drain blocks new work, settles in-flight effects, revokes identity, removes host safely |
| P11.33 | Rate limits, quotas and abuse controls | Per-server/per-command bounds, queue fairness, payload and concurrency budgets |
| P11.34 | Rust qualification, security review and G3 Linux matrix | Pinned toolchain CI; fmt/check/test/clippy; 16-case G3 plus added mTLS, proxy and rollback chaos cases |

P11.28f added the peer-bound HMAC envelope and durable nonce replay ledger.
P11.28g adds a private-address Rustls mTLS listener with mandatory client-auth
verifier, ALPN, session-resumption disablement, bounded framed RPC, a trust-
generation-scoped identity/revocation port and typed dispatch into the
journal-backed coordinator. P11.28h adds a registry-backed leaf DER SPIFFE URI
SAN resolver, exact SHA-256 certificate enrollment/revocation records, healthy-
host eligibility and an encrypted HMAC keyring with bounded overlap rotation.
The source remains Slice 26-derived; the separately reported Slice 33 gateway
is not present, so CA issuance/trust bundle composition and gateway control-plane
integration are not claimed. Concrete Caddy/Nginx host controllers, Rust/runtime
qualification and public traffic promotion also remain pending.

## Required invariants

- Control-plane storage is authoritative for jobs, deployment saga generations, command identity and session fencing.
- Agent commands are typed, bounded, deny-unknown-fields, step-scoped and bound to server/app/deployment/spec digest/fence.
- Every non-idempotent runtime effect has a stable operation identity that survives job retries; a job fence alone is not sufficient to deduplicate a host-side effect.
- Agent marker state is private, durable and integrity-checked. Marker loss, state-volume rollback or cloning is a hard operator hold.
- A runtime `404` is the only observation that means a named container is absent. Permission, daemon, transport and parse failures remain unknown, never absence.
- Container adoption requires exact managed labels, image digest, deployment identity and fence. A matching name alone is not ownership proof.
- Image tags are never promoted as pinned identity. The actual digest and signature/provenance policy result are persisted before create.
- Secrets and mounts remain disabled until recipient-encrypted transfer and path authorization have independent end-to-end tests.
- Remote upstreams are never accepted from tenant or agent request JSON. The control plane derives them from authoritative server inventory plus exact runtime observation.
- Proxy candidate digest, proxy accepted config, active worker readback, mTLS authorization and external reachability are separate evidence objects.
- Promotion and commit require exact deployment identity, host identity generation, upstream, proxy generation, candidate digest and probe receipt.
- Rollback is not complete until the prior route is restored and read back and the prior deployment passes health verification.
- If outcome is ambiguous, inspect; never infer absence from timeout, process death, failed acknowledgement or missing marker.

## P11.25d progress — immutable deployment identity and durable receipts

Schema-v2 deployment specifications now carry a stable `deployment_fence`,
independent of the mutable job-attempt `fencing_token`. Existing schema-v1
specifications remain readable and their original saga fence is backfilled into
the new identity column. Worker container ownership labels use the immutable
identity for v2 while the command envelope continues to carry the active job
fence.

A new append-only receipt table binds one logical step to app/deployment/server,
identity fence, spec digest, step key, command kind, parameter digest, first
acknowledged command ID, job attempt and result digest. Receipt persistence
checks the current live job lease and exact acknowledged command in one SQLite
write transaction; SQL triggers independently enforce command/step/lease and
identity relationships. A retry under a newer job fence may reuse the first
receipt only when the semantic step identity and result match exactly.

The generic remote command handler has receipt readback/persistence plumbing,
but the `deploy.remote` saga still deliberately parks before external effects.
No deployment step is dispatched by the saga yet. Rust compilation/tests and
live agent/runtime qualification are not claimed.

## Baseline facts from P11.25b

P11.25a adds the `step_key` dimension to durable command identity, preserving the historical `legacy` command namespace and binding local execution markers to step/kind/parameter digest. P11.25b adds typed worker handlers for digest-pinned image pull, ownership-bound create/adoption, start with exact runtime-ID readback, and bounded health verification. P11.25d separates stable deployment identity from the job-attempt fence and adds a durable receipt table for acknowledged worker steps. Runtime calls have explicit deadlines.

The end-to-end deploy workflow is still disabled. The control plane still parks `deploy.remote` before agent-side effects and does not enqueue these step commands. The receipt schema and receipt-gated storage transitions are integrated, but they are not yet driven by a live saga dispatcher. Saga-step dispatch, caller-approved resource policy, and the full recovery policy around ambiguous external effects remain to be built. The handlers are not evidence that any real deployment has run.

Implemented: enrollment and bearer credential exchange; heartbeats; step-scoped durable command IDs and marker identity binding; command queue and acknowledgements; durable delivery leases; private started/finished markers; control-plane agent-session epochs; `app.describe`, `app.stop`, and `log.fetch`; server inspect/logs/stop producers; deployment saga intent/event ledger; typed remote-upstream candidate rendering for Caddy and Nginx; Caddy and Nginx local route ownership.

Not implemented or not qualified: durable control-plane orchestration of the worker deploy primitives; authoritative trusted image policy/attestation; live cross-restart effect reconciliation driven by the saga; caller-approved runtime resource profile; agent-side mTLS listener/gateway and authorization; authoritative host identity provisioning/rotation/revocation; remote proxy activation and commit receipt; remote health/external probes; real compensation/rollback; automatic ambiguous-effect reconciliation; complete drain/decommission verification; rate-limit and fairness qualification; Rust toolchain qualification; multi-host Linux G3.

## Acceptance gates

### Source and unit gate

`cargo fmt --all -- --check`, `cargo check --workspace --all-targets`, `cargo test --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`; no ignored P11 test failures.

### Integration gate

Run a real control plane, two enrolled Linux agents, one supported runtime, and both proxy engines. Execute a full deploy to one agent, verify the pinned digest and exact container identity, then verify host mTLS forwarding and external TLS/HTTP reachability. Execute a second deployment, prove blue-green preservation and commit, then rollback and prove the previous route/workload restored.

### Failure gate

Run the existing G3-01 through G3-16 matrix and add: invalid/revoked client certificate; server cert rotation during a prepare; stale proxy generation; candidate accepted but readback lost; external probe split-brain; Nginx failed reload after candidate publish; Caddy ETag conflict; agent gateway target tampering; container name squatting; wrong labels/image; image tag retargeting; missing agent marker volume; and rollback interrupted between route restore and runtime compensation.

### Release gate

Publish machine-readable evidence with source commit, Rust toolchain, OS/kernel, runtime engine/version, proxy/version/modules, test IDs, logs, command/saga/route IDs, image digest, certificate identity generation, and explicit pass/fail. No production-ready claim if any mandatory row is skipped.


## P11.25c progress — agent command dispatch fencing

The SQLite agent-command claim path now checks the command's `job_id` and
`fencing_token` against the current job row and only delivers commands while
the job is `running` or `inspecting`. The predicate is repeated in the
conditional `UPDATE`, not merely applied to the initial selection. This closes
a stale-pending-command dispatch hole where an acknowledgement would later be
rejected but the external effect might already have run. The new integration
regression leaves an old-fence command pending across job reclaim and proves
only the replacement fence can be delivered.

This does not revoke an effect that was already in flight before a job fence
changed. Runtime actions therefore still require deterministic names, exact
ownership readback, idempotent/adopt semantics, bounded execution, and explicit
ambiguous-outcome reconciliation. The deployment handler remains parked and
no remote deployment dispatch is enabled by this increment.


## P11.25c progress — command delivery fencing

P11.25c adds a current-job-fence check to both candidate selection and the
conditional dispatch update. Commands can only be claimed while their owning
job remains `running` or `inspecting` and the command fence equals the current
job fence. A stale pending command from a prior attempt remains inert. See
`P11-25c-command-delivery-fencing.md` and the matching validation-report entry.

This does not stop an already-running external effect. It also does not yet
solve the immutable remote-deployment spec-fence versus per-attempt job-fence
problem, so the control-plane deploy handler remains disabled.

## P11.25e progress — frozen runtime policy and Docker network fail-closed behavior

P11 deployment schema v3 now includes a secret-free runtime policy snapshot
for CPU, memory, PID limits, network, port allowlist, user namespace and
read-only-root settings. The policy is included in the canonical specification
digest and reconstructed by the worker into `ContainerSpec.isolation` rather
than dropping the app's isolation profile. Host mounts are not serialized and
remain a preflight blocker.

The implementation review exposed two Docker adapter failures that would
otherwise have weakened this policy: per-app networks were reused without
verifying Docker's `Internal` setting, and network creation failure fell back
to the unrestricted default `bridge`. Network names now use the full app UUID,
network labels bind ownership to the exact app, existing and newly-created
networks require authoritative label/`Internal: true` readback, and failure is
surfaced instead of downgrading. Docker `NetworkPolicy::Egress` is rejected
until nftables enforcement and readback are implemented; a Docker bridge's
`Internal: false` setting is not an egress allowlist.

Legacy prefix-only networks are not automatically adopted or removed because
their exact app ownership cannot be proven from the old 32-bit name. Existing
containers remain attached; new containers use the new unique network name.
Operator inspection is required before cleaning up legacy networks.

This is a runtime-policy hardening increment, not an activation milestone.
`deploy.remote` remains parked before external effects, and the remaining
receipt-backed saga sequencing, image trust/attestation, secret and mount
transfer, remote proxy activation, verified rollback, crash recovery, Rust
qualification and live multi-host G3 acceptance remain open. See
`P11-25e-runtime-policy.md`.


## P11.25f progress — receipt-gated saga transitions

The saga storage API now requires the current deployment job's exact fence and
unexpired `running`/`inspecting` lease before any phase update. This check
reserves SQLite's writer before reading saga state, so a reclaimed/expired
attempt cannot commit a late transition. A prior valid receipt can still be
reused by the new attempt. The API also requires the canonical acknowledged
worker receipt before it can record `ImageResolved`, `ImagePulled`,
`ContainerCreated`, `ContainerStarted`, or `HealthVerified`. It reads the
receipt inside the same SQLite write transaction as the saga generation
compare-and-set and event append, then validates immutable
app/deployment/server identity, deployment fence, spec digest, canonical
operation and result fields. The container
phases are bound to the exact container ID/name/host port/image; health is
bound to the exact container and declared path, with latency matching the
worker result.

Migration 0053 adds database triggers so direct SQL callers cannot bypass
either the live-job lease requirement or the receipt requirement. It also
requires `step_key == kind`, with the existing `(deployment_id, step_key)`
primary key enforcing one canonical receipt for each operation kind. The migration avoids deduplicating or
rewriting any historical receipt rows.

The control-plane `RemoteDeployHandler` remains deliberately parked before
external effects; P11.25f does not dispatch commands. `cargo`, `rustc` and
`rustfmt` are unavailable, so Rust formatting, compilation, tests and Clippy
remain unverified. See `P11-25f-receipt-gated-saga-transitions.md`.


## P11.28a progress — engine-neutral remote proxy transaction contract

This P11.28a source increment adds the shared lifecycle contract for remote proxy operations to the available Slice 26 baseline. It is not yet merged with the separately reported Slice 33/P11.27b host gateway because that source archive was not supplied in this session. A transaction binds the selected engine, operation UUID, monotonic proxy generation, expected previous generation, immutable deployment fence, and the candidate's app/deployment/server/host/identity-generation values. Validation rechecks the candidate digest and rejects engine-format substitution. Caddy JSON is constrained to the generated reverse-proxy mTLS structure, including the explicit `network_proxy: { "from": "none" }` setting, file-backed CA, client certificate/key paths bound to the exact server and identity generation, exact SNI, fixed five-second dial/handshake deadlines, bounded read timeout and no insecure-verification option. Nginx candidates are checked against a bounded generated-template grammar with exact host/upstream/TLS directives and safe identity paths.

The receipt model distinguishes `Prepared`, `Committed`, `Restored`, and `NeedsOperator`. Prepared evidence binds the previous route presence/digest and whole-config snapshot. Later receipts must preserve that exact rollback snapshot. A committed receipt is accepted only when the running-engine generation and candidate digest exactly match the transaction. Restore evidence must use a generation newer than the attempted generation and prove the exact prior route digest (or its absence) is active again. Independent readback is bound to app, deployment and deployment fence as well as server, host, generation and candidate digest. The `RemoteProxyLifecyclePort` contract requires durable prior-state capture, idempotent commit, read-only operation inspection for recovery, independent worker readback and generation-CAS restore.

**Boundary:** this is contract and validation groundwork, not remote activation. No Caddy or Nginx lifecycle adapter implements the new port yet; no durable transaction journal, control-plane policy distribution, host mTLS request handler, authenticated activation receipt, traffic promotion or rollback wiring is added. `deploy.remote` remains parked. This increment therefore does not change P11 deployment eligibility. Rust formatting, compilation, unit tests and Clippy remain unverified because the supplied environment has no Rust toolchain.


## P11.28b progress — durable remote proxy operation journal

P11.28b adds the SQLite operation-journal port and adapter on the available Slice 26/P11.28a baseline. The journal records `Intent` before any future host-side effect and only advances to `Prepared` when a caller supplies a validated `Prepared` receipt, opaque snapshot UUID and snapshot digest matching the receipt's `previous_config_sha256`. A unique partial index reserves one unresolved operation per `(server_id, host)`; per-host generations are unique. A bounded 5–300 second lease uses a monotonically increasing fencing token. Prepare and terminal writes compare the operation ID, immutable request digest, lease owner, fence and live lease in the SQL update predicate. Phase and lease events are append-only. Same-receipt terminal retries are idempotent, and `NeedsOperator` deliberately retains hostname ownership and is not automatically claimed during recovery. Persisted transactions are rehydrated through a private wire DTO that reruns candidate validation without making `RemoteUpstream` generally deserializable.

The P11.28b SQLite verifier executes the actual 0054 migration and tests legal phase movement, lease fencing metadata, immutable transaction/snapshot evidence, hostname serialization, terminal no-reopen and event immutability. It does not compile or execute the Rust adapter. The actual rollback snapshot blob and fsync writer, Caddy/Nginx lifecycle adapters, loaded-worker readback, authenticated mTLS receipts, external probes and saga wiring remain pending. Slice 33/P11.27b source was not supplied; no integration with that gateway is claimed. Rust fmt/check/test/Clippy remain unverified because the toolchain is unavailable. The focused P11.28b verifier finished **49 PASS / 0 FAIL**; the full inherited P09–P11 static/SQLite chain finished **609 PASS / 0 FAIL** and applied all 47 SQLite migrations sequentially. Python compilation and shell syntax checks passed. The full gate then stopped with exit 127 because `cargo`, `rustc`, `rustfmt` and `clippy-driver` are unavailable; Rust compilation, unit tests and Clippy are not qualified.


## P11.28c progress — encrypted, crash-safe proxy rollback snapshot store

P11.28c adds `sovereign-proxy-snapshot` as a separate host-local crate. It requires an external `SnapshotKeyProvider` and has no plaintext/default-key mode. Snapshot blobs use XChaCha20-Poly1305; AEAD associated data binds the envelope header, key ID, operation UUID and snapshot UUID. The plaintext SHA-256 must match the prepared receipt before writing and is rechecked after decrypt. The private root is traversed using descriptor-relative `openat` with `O_NOFOLLOW`, and its final directory must be owned by the service UID with group/other permissions disabled. UUID-only blob names, mode 0600, bounded 8 MiB default/64 MiB maximum reads, immutable no-replace publication, file fsync, directory fsync and authenticated post-publication readback protect the snapshot boundary.

The GC interface requires an authoritative retained-ID set and caller-held host-level coordination; it only removes old, unreferenced blobs after authenticated read and is bounded to 1,024 deletions/10,000 entries. It is not wired to the journal, so automatic GC is not enabled. A production key provider, journal/host-handler integration, Caddy/Nginx lifecycle adapters, P11.27b gateway source integration, authenticated receipts and worker readback remain open. Eight Rust tests are authored but cannot be run here: `cargo`, `rustc`, `rustfmt` and `clippy-driver` are absent. The increment is source-level only; public proxy traffic promotion remains disabled. The source baseline is Slice 26/P11.28b because Slice 33 was not supplied.


## P11.28d progress — cross-process snapshot lifecycle lock

P11.28d adds a non-cloneable `SnapshotMaintenanceGuard` backed by a stable, service-owned, owner-only `.maintenance.lock` file and an exclusive kernel `flock`. It also adds `persist_prepared_with_snapshot`, an async helper that validates the prepared receipt and operation fence, runs filesystem work on Tokio's blocking pool, persists/authenticates the snapshot, awaits `RemoteProxyJournalPort::persist_remote_proxy_prepared` while the same guard remains held, and releases only after the journal call returns. The file is opened descriptor-relative with no-follow semantics, validated as an empty single-link regular file, and directory-synced before use. Lock acquisition has a bounded timeout, and the guard binds the exact pinned root and lock inode; snapshot mutation reopens the path and verifies it still names the locked inode. `put`, `delete`, and `collect_garbage` now require the guard, which closes API-level bypasses and defines the two required atomic windows: snapshot write through journal `Prepared` pin, and journal retained-reference scan through GC deletion. GC never unlinks the stable lock inode.

Four additional Rust tests are authored for independent-handle lock contention/takeover, wrong-root guard rejection, lock-file symlink substitution and historical-key reads after active-key rotation. The external key provider remains a test seam; no production key vault is added. The helper is not yet invoked by the actual host prepare handler, and the production retained-reference scanner is not yet wired around the same guard, so automatic production GC stays disabled. Rust tests remain unexecuted because the toolchain is absent. This source increment remains based on Slice 26/P11.28c; Slice 33 gateway source was not supplied.


## P11.28f progress — peer-bound authenticated activation protocol

P11.28f adds a strict versioned activation request for `Prepare`, `Inspect`,
`Commit`, `Readback` and `Restore`. The envelope binds the complete validated
remote proxy transaction, operation/request UUID, single-use nonce and a
5–120 second validity interval. Restore requires a monotonic generation
greater than the candidate generation. HMAC-SHA-256 signs a domain-separated
frame containing the request plus the verified peer SPIFFE URI and leaf
certificate fingerprint; MAC keys are held in zeroizing memory and are
zeroized even when authenticator configuration validation fails. Request and
envelope `Debug` output redacts the nonce, MAC and candidate route config.

The peer identity is expected to be produced by a real mTLS acceptor and must
match `spiffe://sovereign/proxy/<server-uuid>` for the exact transaction host.
The HMAC is defense-in-depth and does not replace mTLS certificate chain,
EKU, validity, trust-generation or revocation checks. Since the Slice 33
gateway source was not supplied, this increment does not claim to implement or
connect the TLS listener.

Migration 0055 adds a durable nonce replay ledger keyed by the exact leaf
certificate fingerprint and nonce. Expiry is strict; the 0–30 second clock
skew applies only to the not-before boundary, preventing an expired envelope
from being accepted after its nonce is pruned. The SQLite adapter removes the
exact expired key and reclaims at most 256 unrelated expired rows, then inserts
the nonce in one write transaction; a unique key allows only one concurrent
claimant. Authenticated dispatch is available only
after MAC, audience, expiry and durable replay checks succeed. Rust tests cover
peer binding, tampering, expiry, nonce reuse, per-certificate separation and
concurrent claims, but remain unexecuted because the Rust toolchain is absent.
The focused Python verifier executes the migration and its SQL constraints.
Concrete Caddy/Nginx host controllers, the real mTLS transport, key rotation
and runtime proxy activation remain pending; public proxy promotion stays
disabled.


## P11.28g progress — private mTLS activation listener and coordinator dispatch

P11.28g adds `sovereign-proxy-activation-server`. The listener binds only to
loopback/private/link-local addresses, constructs Rustls server configuration
with mandatory client-certificate verification, and fixes ALPN to
`sovereign-proxy-activation/1`. It disables server session storage, TLS 1.3
tickets and early data so each one-request connection revalidates the client
certificate. The exact leaf fingerprint is computed from the TLS peer
certificate bytes. A required host resolver supplies the exact SPIFFE URI only
after trust-generation/enrollment and current revocation checks.

The listener uses a four-byte big-endian bounded frame, one JSON request per
connection, 64 KiB request limit, bounded certificate chain, concurrency and
handshake/I/O/dispatch timeouts. Only a typed
`AuthenticatedRemoteProxyActivation` can reach the dispatcher; dispatch results
are revalidated against the authenticated request before response. The core
now exposes a typed dispatch port, and `RemoteProxyCoordinator` implements it
for Prepare/Inspect/Commit/Readback/Restore.

This is not yet a Slice 33 integration: the archive used is P11.28f derived
from Slice 26. Its concrete peer identity/revocation resolver, protected host
HMAC key provider, engine-side Caddy/Nginx controllers and activation receipts
remain pending. Existing `ProxyPort::apply_candidate` methods do not satisfy the
remote lifecycle/host-controller contract and are not used as a downgrade.
Rust compilation, tests, formatting, Clippy and live TLS/multi-host qualification
are unverified because the Rust toolchain is absent. Public promotion remains
disabled.

**P11.28 gate:** Caddy/Nginx prepare/commit/readback/restore adapters remain pending; remote traffic promotion remains disabled until those adapters, the host gateway integration and runtime qualification are complete.
Slice 33 gateway integration remains pending until the P11.27b source archive is supplied and its host-side gateway can be inspected and merged.


## P11.28h progress — enrolled proxy peer identity and protected HMAC key lifecycle

P11.28h supplies the concrete host-side registry/key primitives expected by
the 28g listener, without pretending the unavailable Slice 33 gateway has been
merged. `RegistryBackedRemoteProxyMtlsPeerIdentityResolver` recomputes the exact
leaf certificate SHA-256, parses a single URI GeneralName from the DER
subjectAltName extension with bounded definite-length parsing, restricts the
identity to `spiffe://sovereign/proxy/<server-uuid>`, and checks the durable
certificate record's exact server, fingerprint, trust generation, validity
window and current revocation state. SQLite enrollment is immutable, audited,
allowed only for a healthy host, and revocation is one-way. Registry reads
re-check current server status so draining/unreachable/removed hosts cannot
authenticate from a stale enrollment row.

`ProtectedFileActivationKeyProvider` keeps only `SecretsPort` ciphertext in a
service-owned mode-0700 directory, uses mode-0600 no-follow regular files, a
bounded cross-process `flock`, atomic temp-write/fsync/rename/directory-fsync
publication and authenticated readback. The keyring supports an active key plus
a bounded prior-key overlap, uses schema version 2 and an append-only bounded
key-ID tombstone list (512 identifiers); it fails closed when the tombstone
capacity is reached rather than silently recycling an old key ID. Key material
is zeroized and Debug output does not expose it.

The keyring consumes the existing `SecretsPort`; no new master key, KMS or CA
issuer is invented. Operators must inject a production SecretsPort backed by
the host's protected master key, provision the exact server CA verifier and
trust generation, enroll leaf certificate fingerprints, and compose the
resolver/key provider into the listener. Since Slice 33/P11.27b is absent from
the available archive lineage, its identity/CA/revocation implementation is
not integrated or claimed. Caddy/Nginx `RemoteProxyHostControllerPort` adapters
remain absent; no live proxy mutation or public traffic promotion is enabled.

Rustfmt/check/test/Clippy and runtime Linux filesystem/TLS qualification remain
unverified until the pinned Rust toolchain is available.


## P11.28i progress — explicit CA/CRL trust and encrypted host TLS key composition

P11.28i adds a bounded `RemoteProxyActivationTrustBundle` builder that creates
Rustls' WebPKI client-certificate verifier from explicit DER root CA and CRL
sets. At least one root and one CRL are mandatory; root count, CRL count,
per-object bytes and combined 2 MiB bundle size are bounded; duplicate DER
objects are rejected; and an order-independent domain-separated SHA-256 binds
the exact trust set to a monotonic generation. The verifier requires client
certificates, checks revocation through the complete verified non-root chain,
rejects unknown revocation status, and enforces CRL `nextUpdate` expiry. The
server certificate chain is separate from the encrypted server private key.

The host composition now obtains the TLS server private key by `SecretId`
through `StoragePort`, requires the exact secret name
`sovereign.proxy.activation.server_private_key` and `Active` status, decrypts
through the injected `SecretsPort`, bounds ciphertext and DER size, and uses a
zeroizing plaintext buffer before Rustls consumes the DER key. The same
composition wires the existing protected HMAC keyring, certificate registry,
replay ledger, durable trust-generation port and authenticated dispatcher.

Migration 0057 persists a server-scoped CA/CRL generation+digest high-water
mark with monotonic update/delete guards; independent hosts in the same
control-plane database can rotate trust independently. `SqliteState` performs
audited bootstrap and compare-and-swap advancement keyed by exact `ServerId`. Full TLS keypair construction is completed
before the durable generation is consumed, and the new acceptor is swapped
under one write lease only after the durable CAS commits. Same-generation
server leaf/key rotation is allowed only when the CA/CRL trust digest remains
identical.

**Anti-rollback limitation:** the SQLite high-water mark protects normal
process restarts but not a privileged rollback to an older database backup.
Restore/fork resistance requires an additional independently protected remote
authority or hardware monotonic counter; neither is supplied by this increment.

The 28i focused verifier executes migration 0057 in SQLite and validates the
CA/CRL and PKCS#8 test fixtures with OpenSSL. This is source/SQLite/fixture
verification only. `cargo`, `rustc`, `rustfmt` and `clippy-driver` are not
available, so Rust formatting, compilation, unit tests and Clippy remain
unverified. No live Rustls handshake, production SecretsPort/key-vault
integration or multi-host acceptance is claimed.

This archive remains derived from Slice 26/P11.28h. The separately reported
Slice 33/P11.27b gateway source was not supplied. Concrete Caddy/Nginx remote
host-controller prepare/commit/readback/restore adapters remain absent; the
transaction coordinator therefore cannot activate public proxy traffic.
Public traffic promotion remains disabled.


## P11.28j progress — Caddy/Nginx engine-specific candidate syntax preflight

P11.28j adds the common `RemoteProxyCandidatePreflightPort` and immutable
`RemoteProxyCandidatePreflight` evidence. The evidence binds the exact operation
digest, engine, server/app/deployment identity, deployment fence, hostname,
candidate digest, active-config digest, engine-specific validation method and
validation timestamp. It is explicitly not a prepare receipt and cannot be
used to authorize commit or prove an active route.

The Caddy adapter builds a complete proposed JSON config by cloning the
current `/config/` document, inserting the exact candidate route ahead of
existing routes, and rejecting route-ID reuse, unparsed host selectors,
wildcard/exact hostname conflicts and routes whose ownership cannot be
proven. It writes the 16 MiB-bounded JSON to a private exclusive mode-0600
file, invokes `validate --config <file> --adapter json` through the exact
`/proc/<pid>/exe` owning the loopback admin socket, removes the temporary
file, and rechecks the active config digest and process/socket identity.

The Nginx adapter holds the existing cross-process mutation lock, verifies
the exact currently loaded Sovereign generation through the loopback worker
probe, rejects conflicts with the managed route table, wraps the generated
mTLS snippet in a bounded standalone `http {}` configuration, and invokes
the configured Nginx binary with `-t`. The private test file is removed and
the live config digest and loaded worker generation are checked again. The
identity-file reader now reserves its bounded read allocation inside
`Zeroizing<Vec<u8>>`, avoiding a reallocation that could leave freed private-key
bytes uncleared. Cargo.lock was reconciled with direct Caddy/Nginx adapter
dependencies already present in their manifests.

The focused 28j verifier checks source contracts, candidate evidence binding,
engine-specific dispatch, private staging, executable selection, bounded
validation and non-mutation invariants. The optional Nginx runtime smoke test
extracts the actual raw renderer template, fills only its fixed typed
placeholders, generates a real CA/client certificate fixture with OpenSSL and
runs the installed Nginx `-t` parser. This proves that this Nginx build accepts
the renderer's syntax; it does not prove that the Rust code compiled or that a
live proxy was changed.

**Boundary:** this increment is syntax preflight only. Nginx tests the candidate
snippet in a standalone HTTP context, not a complete production `nginx.conf`
with every operator include/module. Caddy validates the complete JSON config
returned by its admin API, but neither engine is mutated. No host-side remote
operation journal, mTLS dispatch-to-controller integration, authenticated
prepare/commit receipt, active route promotion or rollback is implemented
here. Concrete `RemoteProxyHostControllerPort` adapters remain pending. The
archive is still Slice 26-derived; Slice 33/P11.27b source was not supplied.
Rust formatting, compilation, unit tests and Clippy remain blocked by the
missing Rust toolchain. Public traffic promotion remains disabled.


## P11.28k progress — durable host controller and Caddy engine mutation boundary

P11.28k adds `RemoteProxyEnginePort`, a typed engine mutation boundary for
capturing the exact prior state, running candidate preflight, generation-fenced
commit, exact active-config readback and restore from the authenticated prior
snapshot. Snapshot bytes are `Zeroizing<Vec<u8>>` and diagnostic formatting
redacts them.

The new `sovereign-proxy-host-controller` crate implements
`RemoteProxyHostControllerPort` over the host-local journal and encrypted
snapshot store. It validates transaction identity and engine, writes host
Intent before engine actions, claims a fenced journal lease, captures prior
config, requires the preflight active-config digest to match the capture,
persists the encrypted snapshot before Prepared, verifies it before commit,
reconciles ambiguous commit by exact engine readback, and records Committed or
Restored only after route/generation verification. The host journal/snapshot
pair is explicitly host-local and not shared across unrelated agents.

`CaddyProxy` now implements `RemoteProxyEnginePort`. It captures the full
bounded Caddy admin config, uses the full candidate syntax preflight before
mutation, binds that proof to the exact config digest read under the root ETag,
performs a conditional server PATCH, uses a remote-specific generation marker
whose digest is checked against the exact `srv0.routes` array, re-attests the
admin-socket owner before/after mutations and readback, and restores only when
the currently active complete server object exactly matches the candidate-
derived expected object. Remote route replacement for a host that already has
a route remains fail-closed; the first lifecycle only supports a previously
absent exact target route. External synthetic traffic probes remain required.

The Caddy and local desired-route generation marker namespaces are separate.
After remote ownership is claimed, local reconciler mutations do not treat the
remote marker as their own state and fail closed rather than silently changing
remote routes.

**Nginx is not yet an engine controller.** Its P11.28j preflight still works,
but its current `LiveNginxConfig` representation stores local `DesiredRoute`
items and would lose or misinterpret remote mTLS snippets during a later local
reconciliation. Implementing Nginx requires a typed mixed-route model, canonical
remote-route metadata and one complete config renderer/provenance format; raw
text appending is intentionally not used.

The focused 28k verifier is source/metadata validation only. Rust compilation,
Rust tests, rustfmt and Clippy remain unverified because the toolchain is not
available. Caddy is absent, so no live Caddy Admin API mutation test is claimed.
Nginx's previous parser smoke only validates the candidate snippet; it is not a
remote route lifecycle test. The Slice 33/P11.27b gateway source was not
supplied and is not merged. Public traffic promotion remains disabled.


## P11.28l progress — typed Nginx mixed-route model and remote engine controller

P11.28l replaces the Nginx local-only generated-file assumption with a single
canonical typed model containing local `DesiredRoute` values and strict remote
`NginxRemoteRouteRecord` values. The generated `vhosts.conf` provenance header
contains a bounded base64 manifest split into 3,000-byte comment chunks to
stay below Nginx's configuration parser line buffer; continuations are bounded
and reassembled before decoding. Local reconciliation parses and preserves
all remote records; a stale legacy file without the typed manifest is upgraded
through a local desired-route reconciliation before remote activation is
allowed. Active remote routes render their exact validated mTLS snippets;
tombstones remain in the manifest/probe but do not emit public server blocks.

The renderer bounds the remote manifest to 2 MiB and the complete managed
configuration to 16 MiB. A per-host worker receipt on loopback port 20191 uses
the full SHA-256 hostname token and reports generation, route presence and
candidate digest. The listener owner is process-attested against the configured
Nginx executable. `NginxProxy` now implements `RemoteProxyEnginePort` for prior
state capture, mTLS candidate preflight, generation-CAS commit, readback and
restore. Commit uses the whole-file preflight digest, cross-process mutation
lock, full-config `nginx -t`, atomic publication, graceful reload, whole-file
worker-generation readback and target-host route receipt. Restore preserves
unrelated current routes and records prior absence as a newer-generation
tombstone.

The new Rust regression exercises mixed local/remote manifest round-trip,
local-reconcile preservation, full 64-hex route-probe token consistency,
tombstone rendering and exact/wildcard hostname conflict rejection. A new
optional Nginx runtime smoke extracts the actual Rust remote-route template,
creates valid mTLS fixtures with OpenSSL, composes representative mixed-route
and tombstone configurations, then validates the full 2 MiB decoded manifest
bound wrapped into comment chunks with `nginx -t`. This is a syntax-only
process; it does not mutate live Nginx or execute the Rust renderer.

The focused 28l verifier is source/metadata validation. Rust compilation, unit
tests, rustfmt and Clippy are still blocked because `cargo`, `rustc`, `rustfmt`
and `clippy-driver` are unavailable. No live Nginx engine mutation or multi-host
crash-injection test is claimed. Post-terminal compensation remains a distinct
durable transaction and is not implemented in this increment. The separately
reported Slice 33/P11.27b gateway source was not supplied and remains
unintegrated. Public proxy promotion remains disabled.
