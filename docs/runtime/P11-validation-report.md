# P11 Fleet Validation Report

**Snapshot:** P11.13–P11.20 durable remote deployment saga increment  
**Date:** 2026-11-21  
**Status:** Static source checks and SQLite contract exercises pass; Rust and live-fleet qualification not run.

## Implemented in this increment

- Added migration `0049_agent_instance_lease.sql` with active instance UUID,
  monotonically increasing epoch, and lease expiry on each enrolled server.
- Added a per-state-directory kernel `flock` lock with no-follow open and
  private-file checks; added a fresh UUID session claim before marker recovery
  and command polling.
- Added a 180-second control-plane lease renewed by 30-second heartbeats.
  A different live instance is rejected; takeover after expiry increments the
  epoch, including reclamation using the same UUID after expiry.
- Bound heartbeat, command poll, command inspection and acknowledgement routes
  to the instance UUID/epoch. Command claims and acknowledgement CAS now take
  SQLite's write reservation before session validation so takeover, claims and
  acknowledgements are serialized within the control-plane database. This does
  not cancel an external runtime effect that has already started.
- Added regression coverage for live-session exclusion, renewal, takeover,
  same-UUID epoch advancement, stale ack/release rejection, and successor
  redelivery of the same expired command identity.

- Added `sovereign server inspect`, `sovereign server logs`, and `sovereign server stop` producers, all
  persisted as normal durable jobs and settled through the existing job engine.
- Remote requests require a healthy Agent/Canary host, matching app/deployment
  identity, and proof that the deployment's origin job targeted that host.
  Read-only inspect/log operations allow Starting, Healthy and Failed states;
  stop remains restricted to Healthy.
- Added registered fenced command handlers for `app.describe`, `app.stop`,
  and `log.fetch`; ambiguous persistence or acknowledgement states remain
  ambiguous and are never blindly converted into a new effect.
- Added migration `0048_agent_command_delivery_lease.sql`. Expired dispatched
  commands become pollable again under the same command ID and fence; a CAS
  prevents competing pollers from winning an unexpired lease.
- Terminal acknowledgements clear the delivery lease.
- Agent started markers use exclusive creation and are never overwritten on
  command redelivery. Existing marker identity/fence must match, otherwise the
  agent fails closed.
- Remote operation handlers renew their engine lease while waiting. If the
  lease is stale, absent, or cannot be renewed after command persistence, the
  handler exits as ambiguous instead of continuing without ownership.
- `app.stop` handler, durable job, and CLI wait budgets now scale with the
  requested 1–300 second worker timeout plus explicit bounded settlement margins.
- Added `sovereign server inspect` as the public producer for `app.describe`.
  It returns actual runtime liveness state and explicitly does not equate that
  with application health or traffic promotion.
- Added status-policy and CLI parser regression tests: inspect/log can target
  Starting/Healthy/Failed; stop can target only Healthy; unknown remote
  operation kinds are denied. `--dry-run` previews remote inspect/log without
  submitting durable jobs or contacting workers.


## P11.13–P11.20 deployment saga increment

- Added a versioned, canonical, secret-free deployment specification bound to app/deployment/server identity and the actual creation fence.
- Added migration `0050_remote_deployment_saga.sql`; the saga row and generation-1 event are committed atomically. Later transitions use generation CAS and monotonic fencing.
- Added exact immutable-digest, canonical-container-identity, bounded health-evidence and compensation-evidence gates. Compensation distinguishes pre-effect abort, image-only retained-cache cleanup, and exact container stop/remove/absence proof. Database triggers reject secret/environment/mount fields and prevent promotion/commit transitions.
- Connected `RemoteDeployHandler` to persist/reuse deployment identity and saga intent, then park before external effects. The handler intentionally does not enqueue the unsupported agent deploy command. `RemoteRollbackHandler` remains fail-closed.
- Added bounded stale-saga recovery that parks ambiguous external effects for operator inspection. It does not attempt blind replay or claim to observe/compensate a container.
- Added `docs/runtime/P11-deployment-saga.md`, SQL failure-boundary exercises, a static source contract verifier, and integrated both verifiers into `scripts/verify-runtime-p11.sh`.
- Remote promotion remains blocked because `ProxyPort` only represents loopback upstreams. There is no safe remote upstream receipt or proxy commit/readback contract yet.

## Executed checks

| Check | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P10 SQLite migration/contract exercises | Passed |
| P11 static invariants | 105 passed |
| P11 deployment-saga source contracts | 25 passed plus negative agent-dispatch check |
| P11 deployment-saga SQLite failure-boundary exercises | Passed |
| All SQLite migrations (43 files, in order) | Passed in in-memory SQLite |
| P11 SQLite credential, delivery-lease and session-fencing exercises | Passed |
| P11 delivery-lease SQL exercise | Passed |
| Python syntax checks | Passed |
| Shell syntax checks | Passed |
| Archive integrity | Passed on final packaged artifact |

The integrated P11 acceptance script executes the static and SQLite checks, then stops at the Rust-toolchain gate in this environment: `cargo`, `rustc`, and `rustfmt` are unavailable. A stale domain unit test that still expected remote promotion has been corrected to assert the currently blocked promotion graph; that Rust test remains unexecuted here.

## Not established by these checks

- Rust compilation, formatting, Clippy, or unit/integration test execution.
- Live control-plane/agent enrollment and command execution.
- Actual Docker/Podman runtime behavior, including `app.stop` and `log.fetch`.
- Real OS-level `flock` behavior under process death, cloned volumes and different filesystem types; the source has the lock but the cross-host G3 test is not run.
- External runtime effect fencing after an operation has already started. A stale agent cannot poll or ack after takeover, but an already accepted Docker/Podman effect cannot be retroactively cancelled by the HTTP session lease.
- Recovery when the agent's private marker volume is lost, rolled back, cloned,
  or replaced.
- Multi-host network partitions, process crashes, host reboot, long-running
  commands, and drain/decommission under real load.
- High-availability control planes with multiple independent SQLite databases.
  Session fencing requires one authoritative transactional database; this
  increment does not implement distributed consensus or replicated fencing.
- Full remote deployment, health-check, traffic promotion, rollback and
  compensation workflows. The new saga persists intent and parks safely before side effects; see `P11-deployment-saga.md`.

## Acceptance decision

**P11 is not production complete.** P11.13–P11.20 adds an integrated durable-saga foundation, but deliberately does not enable remote create/start/health/promotion or rollback. Static source invariants and SQLite
contract simulations are supporting evidence, not proof of Rust compilation,
external runtime correctness or multi-host safety. Keep remote tenant-facing
execution restricted until the complete Rust test suite and Linux G3
qualification matrix pass.


## P11.21 Slice 17 — Caddy configuration ownership

Implemented source contracts:

- Every Caddy route mutation carries the root-config `ETag` via `If-Match`.
- A 412 is a conflict; there is no blind retry.
- `apply_candidate` performs one atomic server-scope PATCH with generation/digest marker persisted in Caddy `@id` metadata.
- Stale generation and same-generation/different-intent attempts are rejected.
- Unowned routes are preserved in relative order and verified on readback, with managed exact-host routes placed ahead of foreign fallback routes; exact, multi-matcher, wildcard, malformed and unparsed host selectors fail closed.
- Direct add/remove operations verify their active-config postcondition and are permitted only before `srv0` is claimed by the durable reconciler or another owner.
- Deploy and rollback no longer patch routes directly; they wake the reconciler.
- Deploy reports an HTTPS URL only after live proxy inspection confirms the exact host and loopback upstream.
- Route census supports array-shaped live Caddy API output.

Added Rust tests for array census, generation marker/fence semantics, canonical digest ordering, unowned route preservation, host-collision rejection, and legacy mutation fencing. Core deploy tests cover exact active-upstream verification. These Rust tests are authored but not executed in this environment because the Rust toolchain is unavailable.

Caddy's published API documentation states that ETag/If-Match is the supported optimistic concurrency mechanism for overlapping config writes and warns that multi-request transactions are not provided. This increment therefore uses a conservative root-scope ETag and a single server-object PATCH for full route generations. See https://caddyserver.com/docs/api#concurrent-config-changes.

No production promotion claim: no live Caddy integration test was run, and remote mTLS routes remain candidate-only.

## P11.22 Slice 18 — Nginx route ownership parity

- Added a private `.vhosts.lock` kernel `flock`; add, remove, apply and reload serialize on the same config-directory lock.
- Nginx live-file provenance is checked before inspection or mutation: generated-file marker, generation, content SHA-256 and route count must agree. Symlink, hardlink, ownership/mode and external-file cases fail closed.
- Public generation apply now uses monotonic CAS semantics: stale generation rejects, same-generation/same-content is idempotent, same-generation/different-content conflicts. Direct add/remove are generation-zero bootstrap only and fail after the reconciler takes ownership.
- `nginx -t` now receives a standalone config containing the exact staged candidate. This replaces the unused `NGINX_SOVEREIGN_CANDIDATE` environment-variable approach, which did not prove that Nginx parsed the new file.
- Candidate data and directory entries are synced; a failed reload attempts to restore the exact previous file and reload it. Failure to restore is reported explicitly.
- `inspect()` and `reload()` honor the provenance/ownership boundary.
- Added Rust tests for provenance integrity, generation fencing, inter-instance lock exclusion, takeover, and failed-reload restoration.

Validation limitation at the P11.22 baseline: Rust compilation/tests, live reload, crash/power-loss testing, concurrent process stress, and Linux G3 qualification had not been executed in that increment. The fake Nginx integration tests were authored but unexecuted. Authenticated remote upstream candidate generation was then unsupported; P11.23 Slice 19 below supersedes that adapter-level limitation with a read-only candidate builder.

The P11 static source-contract verifier now includes `scripts/verify-runtime-p11-proxy-ownership.py` (35 invariants) and is part of `scripts/verify-runtime-p11.sh`.


## P11.22 — Cross-engine proxy ownership parity (Slice 18)

The Nginx adapter now applies a file-backed ownership and generation protocol:

- `.vhosts.lock` serializes all adapter route writers and reloads using kernel `flock`.
- Live `vhosts.conf` is accepted only when its provenance header, generation, SHA-256 body digest and route count are consistent.
- `add_route` and `remove_route` are bootstrap-only and cannot bypass the durable reconciler after a positive generation is installed.
- `apply_candidate` rejects stale generations and same-generation divergent content; identical retries are idempotent.
- Nginx validates the exact staged candidate in a standalone `events` / `http` test configuration. Failed reload attempts restore the exact previous file and reload it; failed restoration is surfaced.
- The root workspace enables Nix's `user` feature for the effective-UID checks used by the lock and live-file trust boundary.

### Slice 18 checks

| Check | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P11 static invariants | 105 passed |
| P11 deployment saga source contracts | 25 passed |
| P11 remote-upstream source contracts | 58 passed |
| P11 proxy ownership source contracts | 35 passed |
| P10 and P11 SQLite contract exercises | Passed |
| All 43 SQLite migrations, sequentially | Passed |
| Python syntax and Bash syntax | Passed |
| Real Nginx 1.26.3 candidate syntax check (`nginx -t`) | Passed for representative generated `events`/`http` candidate |
| Temporary live Nginx probe + `/proc` socket-owner smoke test | Passed; listener mapped to `/usr/sbin/nginx` |
| Full P11 gate | Stops at Rust prerequisite (exit 127: `cargo` unavailable) |

The Rust tests are authored but not executed. Rust compilation, `cargo fmt`, Clippy, the actual Rust adapter apply/reload/restore path, multi-process stress, process-crash and filesystem-durability tests, and Linux G3 qualification remain outstanding. A representative generated loopback candidate passed the installed Nginx 1.26.3 `-t` parser; a separate temporary live Nginx process served the probe response and its loopback socket inode was mapped to `/usr/sbin/nginx`. These smoke tests do not substitute for executing the Rust adapter against a production Nginx service. The fake Nginx executable tests continue to verify adapter control-flow expectations only. Remote-upstream candidate generation was unsupported in P11.22 and is superseded by P11.23; remote activation remains unsupported.

### Active Nginx worker-generation readback

The generated Nginx file now includes a loopback-only listener on `127.0.0.1:20190`. Its exact response carries the generation, route-body SHA-256 and route count compiled into that loaded Nginx configuration. Port `20190` is in the platform-reserved upstream denylist. The rendered probe block is bound to the file provenance header by exact-template validation, and the route parser excludes this control-only server from application route census.

After reload, `apply_candidate()` now requires the loopback endpoint to return the exact candidate generation/digest/count before returning success. `inspect()` performs the same comparison between the authenticated file and the loaded worker receipt. A successful `nginx -s reload` signal command without the expected worker receipt is treated as failure; the adapter attempts exact previous-file restoration and verifies the prior receipt when that previous config supports the probe. Older Sovereign-generated files remain parseable for a generation-increment migration but cannot be credited as active until the probe-enabled generation is loaded.

The endpoint is loopback-only and discloses only deployment-independent route-generation metadata, not secrets. The fixed port must remain reserved from other local services. Rust tests for response parsing and exact generation matching are authored but not executed here. Actual Nginx syntax acceptance, live worker reload, worker handover behavior, local port collision, restart and G3 testing remain unverified. The loopback probe provides independent worker-loaded-generation evidence; it is not an external DNS/TLS/reachability probe and does not qualify remote-upstream support.


### P11.22 Slice 18 process-attested Nginx worker receipt

The loopback generation endpoint is now accepted only after Linux `/proc/net/tcp` identifies a unique listener inode on the expected IPv4 loopback address and port, and `/proc/<pid>/fd` ties that inode to a process whose canonical `/proc/<pid>/exe` matches the exact root-owned, non-group/world-writable Nginx executable with root-owned, non-writable path components resolved at adapter connection time. The listener inode is checked both before and after the HTTP readback. The inspection path now holds a shared cross-process `.vhosts.lock` (concurrent readers are allowed; writers remain exclusive) while reading file provenance and worker receipt, avoiding a file/worker observation race during concurrent apply.

The probe response parser is bounded to 4096 bytes, requires HTTP/1.1 200, a single exact Content-Length, JSON content type, no transfer-encoding, and a JSON object with no unknown fields. Non-loopback and non-Linux process-attestation paths fail closed. These source-level contracts are checked by the proxy ownership verifier. A temporary live Nginx process was used to smoke-test the listener response and `/proc` socket-owner mapping in this environment, but actual adapter execution, production service UID permissions, reload/handover, local port collision, crash behaviour and G3 qualification still require Linux integration testing.


## P11.23 Slice 19 — Nginx authenticated remote-upstream candidate parity

### Implemented

- Added `RemoteRouteConfigFormat` so a serialized candidate identifies whether `config` contains Caddy JSON or an Nginx `http` snippet. Caddy now tags its existing builder as `CaddyJsonV1`.
- Added an Nginx read-only `build_remote_candidate` implementation. It validates the typed remote descriptor and canonical exact-host route, loads the host/generation CA, client certificate and private key, verifies the control-plane CA/certificate fingerprints, and zeroizes key bytes after hashing.
- Added deterministic Nginx `http`-context candidate rendering with a literal private-IP HTTPS upstream; explicit SNI/name verification; CA verification enabled; client certificate/key; TLS 1.2/1.3; bounded timeouts; and no arbitrary directive surface.
- Restricted generated identity file paths to absolute paths containing only a small Nginx-safe character set. The builder fails closed for noncanonical directories, symlink files, hardlinks, writable identity paths, invalid PEM markers, mismatched fingerprints and unsafe key permissions.
- Bound candidate digest to the engine format, host, complete remote identity descriptor, rendered snippet and actual private-key hash. Candidate output never contains private-key bytes.
- Kept the method read-only: it does not call `apply_candidate`, write `vhosts.conf`, run `nginx -t`, signal Nginx or return an activation receipt. `apply_candidate` continues to manage the existing loopback `DesiredRoute` type only.
- Added Rust regression coverage for rendered mTLS directives, path-injection rejection, identity symlink/mode/fingerprint rejection, private-key rotation and live-config non-mutation. Added the same explicit format assertion for Caddy.

### Validation boundary

The current P11.23 remote-upstream verifier passes **73 source contracts**; the Nginx proxy ownership verifier passes **35 source contracts**. The complete toolchain-independent P11 static and SQLite stages also pass, including all 43 migrations applied sequentially. The full gate stops at the explicit Rust prerequisite because `cargo`, `rustc` and `rustfmt` are not installed in this environment (exit 127).

The source-contract verifier was extended to cover the Nginx candidate, identity-file and renderer invariants. Python/Bash static checks and a real Nginx syntax smoke test are available in this environment. A representative snippet matching the emitted P11.23 directives, using temporary valid CA/client PEM files, passed Nginx 1.26.3 `-t`; it was not emitted by a compiled Rust build, so exact Rust-rendered output and the adapter binary path remain unverified. Rust formatting, compilation, Rust unit tests and Clippy remain unverified because the Rust toolchain is absent. Test PEM fixtures in the Rust tests are marker-only and do not constitute cryptographic validation. Nginx remote candidate construction is not route activation; an Nginx version/module preflight, exact installed-binary candidate validation, authoritative inventory binding, proxy process/readback evidence, agent authorization, external probes, compensation and G3 remain outstanding. P11 and remote deploy/rollback remain **not production complete**.


## P11.24 Slice 20 — Identity-bound runtime observation substrate

- Added `ContainerObservation` and an explicit lifecycle enum to `RuntimePort`, including daemon container ID, canonical name, configured image, lifecycle state, restart count, host-port bindings, and ownership labels.
- Added `RuntimePort::inspect_container(name) -> Result<Option<ContainerObservation>, AppError>`. Only an authoritative Docker `404` is reported as `None`; transport, permission and daemon errors remain errors. This is required to recover an ambiguous create/start operation without treating uncertainty as absence.
- Added control-plane-owned container labels to `ContainerSpec` and forwards them through the Docker adapter. Existing local deploy, preview, rollback and adapter-test construction paths initialize an empty label map; the P11 remote executor will populate reserved ownership labels.
- Added `docs/runtime/P11-end-to-end-completion-plan.md`, which defines the complete P11 release bar, remaining implementation slices, non-negotiable invariants and source/integration/failure/release acceptance gates. Preserved every observed host IP and port binding (including multiple bindings); missing host IP is represented as unknown, never normalized to loopback.

**Qualification boundary:** this increment establishes the runtime observation port and Docker adapter path, but no remote deploy command uses it yet. Rust formatting, compilation, tests and Clippy remain unrun because `cargo`, `rustc` and `rustfmt` are absent and outbound DNS is unavailable in this environment. Docker-daemon integration and G3 remain unrun. P11 remains not production complete.

## P11.25c Slice 23 — Agent command delivery fencing

The durable agent poll/claim path now checks both dimensions of execution
ownership before delivering a command: the owning job must be in `running` or
`inspecting`, its lease must be unexpired, and the command's stored
`fencing_token` must equal the current job row's fence. The same predicate is checked during candidate selection and
again in the conditional dispatch update inside the SQLite write transaction.
This closes a stale-pending-command gap: after a job is reclaimed, an old
pending command is no longer delivered merely because its acknowledgement would
later be rejected.

A regression integration test is authored in `tests/fleet_agent.rs`: it leaves
an image-pull command pending under the old job fence, reclaims the job, proves
the old command remains pending and undelivered, then proves a current-fence
command is claimable. A separate Python SQLite execution contract runs the
production selection/update predicates against stale and current command rows.

| Check | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P11 static invariants | 113 passed |
| Deployment saga source contracts | 25 passed |
| Remote upstream source contracts | 73 passed |
| Proxy ownership source contracts | 35 passed |
| Runtime observation source contracts | 16 passed |
| Step-command identity source contracts | 15 passed |
| Command-fencing source contracts | 7 passed |
| Worker deploy source contracts | 27 passed |
| SQLite command-fence behavior exercise | Passed |
| SQLite migration sequence | All 44 applied sequentially |
| Python and shell syntax | Passed |
| Rust fmt/check/test/clippy | Not run; cargo/rustc/rustfmt unavailable |

This increment fences commands before delivery. It cannot retract an external
effect already in flight when a newer job fence is issued; those operations
still require deterministic identity, exact runtime readback and ambiguous-
outcome reconciliation. The `deploy.remote` handler remains fail-closed and
still parks before side effects. No Docker/Podman runtime or live agent was
exercised, and P11 is not production complete.

## P11.25e Slice 25 — Frozen runtime policy and fail-closed Docker networks

The schema-v3 remote deployment specification now includes the app's
secret-free CPU, memory, PID, network, port, user-namespace and read-only-root
policy. The agent converts that exact digest-bound policy into
`ContainerSpec.isolation`; remote container creation no longer drops it by
setting `isolation: None`. Schema-v3 worker steps also require the service port
in the app `PortPolicy` allowlist, while control-plane preflight parks any
non-authorized port before scheduling a worker operation. Host mounts remain
omitted and blocked pending recipient path authorization.

The Docker network adapter now uses full AppId names and exact Sovereign/app
ownership labels, verifies `Internal: true` by daemon readback for both reuse
and newly-created networks, and fails rather than falling back to the default
unrestricted bridge. Egress allowlists are rejected until their nftables rules
and host-side readback exist. The older prefix-only networks are neither
adopted nor automatically removed because their identity is not authoritative.

| Check | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P11 static invariants | 113 passed |
| P11 deployment saga source contracts | 25 passed |
| P11 remote-upstream source contracts | 73 passed |
| P11 proxy-ownership source contracts | 35 passed |
| P11.24 runtime-observation source contracts | 16 passed |
| P11.25 step-command source contracts | 15 passed |
| P11.25c command-fencing source contracts | 7 passed |
| P11.25 worker/runtime-policy source contracts | 48 passed |
| P11.25d identity/receipt migration and SQLite exercise | 12 checks passed |
| SQLite migrations | All 45 applied sequentially |
| Python and shell syntax | Passed |
| Full P11 gate | Stops at Rust prerequisite (exit 127) |

`cargo`, `rustc` and `rustfmt` are absent, so Rust formatting, compilation,
unit/integration tests and Clippy were not run. Docker network tests are
currently authored but not executed against a live daemon. Remote deployment
saga dispatch, secret and mount transfer, actual egress firewall enforcement,
remote proxy activation, external reachability, rollback, ambiguous-effect
recovery and multi-host G3 remain incomplete. P11 is not production complete.


## P11.25f Slice 26 — Receipt-gated saga transitions

The saga storage transition path now requires the deployment job's exact
current fence and an unexpired `running`/`inspecting` lease for every phase
update. It also requires the exact durable acknowledged worker receipt before
recording image resolution/pull, container creation, container start or
health verification. Both checks run inside the same SQLite write
transaction as the generation CAS and audit event. Migration 0053 adds
independent SQL triggers for live-job fencing, receipt-backed effect phases
and canonical `step_key == kind`; the existing receipt primary key then
allows one semantic operation receipt per deployment without rewriting
historical rows.

| Check | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P11 baseline static invariants | 113 passed |
| P11 deployment-saga source invariants | 25 passed |
| Receipt/identity SQLite adversarial exercise | Passed |
| Current-job fence/lease phase guard | Passed |
| P11 deployment-saga migration/failure exercise | Passed |
| Rust formatting/compile/tests/Clippy | Not run; cargo/rustc/rustfmt unavailable |

Rust regression tests for receipt-gated phase advancement, expired-attempt
rejection and cross-attempt receipt reuse are authored but not executed. The complete P11 script reaches the explicit missing-toolchain
check after the available static/SQLite stages; do not interpret this as a
Rust-qualified pass. The deployment handler remains parked before external
effects. No live agent/runtime/proxy/rollback/chaos/G3 test was performed.
P11 remains incomplete and is not production qualified.
