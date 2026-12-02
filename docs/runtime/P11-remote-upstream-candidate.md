# P11 remote-upstream candidate contract (Slice 15)

## Scope

The original Slice 15 increment introduced the typed, read-only `ProxyPort::build_remote_candidate` contract, the Caddy mTLS candidate builder, and a Linux-only live-process version preflight. P11.23 extends candidate rendering to Nginx and explicitly tags the engine-specific serialization. Both implementations are read-only candidate builders: neither applies remote routes, changes the live route table, returns an activation receipt, or permits deployment-saga promotion.

## Trust boundary

`RemoteUpstream` is a control-plane value. It is intentionally serializable for hashing/evidence but is not `Deserialize`; tenant and agent request JSON must not construct it. A future use case must obtain the descriptor from authoritative host and deployment records and independently prove that:

- `server_id` is the enrolled host that owns the deployment;
- the IP address and TLS server name are the current values in that host's authoritative inventory;
- `deployment_id`, `app_id`, workload generation, assignment generation, host boot identity and runtime-reported host port match the durable deployment state;
- the app's declared/allowed port policy authorizes the container port and the published host port is the result of the admitted runtime allocation;
- the host identity generation is current and not revoked.

That authoritative descriptor factory, certificate enrollment/rotation service, remote-agent TLS listener, certificate revocation propagation and proxy egress/network policy integration are **not implemented by this slice**. The current public struct fields make this a crate-internal trust obligation, not a tenant API.

The Linux preflight has additional deliberate constraints: the configured admin URL must be plain HTTP on `127.0.0.1` with an explicit port; the listener must map unambiguously to one `/proc` PID; `/proc/<pid>/comm` must identify `caddy`; the live executable must be root-owned, regular and not group/world writable; prerelease versions are rejected. It invokes `/proc/<pid>/exe version` directly, never a shell or `PATH` lookup. Permission restrictions, non-Linux platforms, wildcard-bound admin listeners, multiple socket owners, process restart/PID reuse, deleted binaries, and malformed version output all fail closed. The result is a point-in-time attestation only; a mutating operation must repeat the check immediately before and after applying configuration. Callers use `CaddyProxy::preflight_remote_upstream_support().await` to obtain the observed semantic version, owning PID, process start-time ticks and listener inode. The current implementation exposes this preflight for the next route-apply increment but does not call it from a mutating path because no remote route-apply method exists yet.

## Address and hostname policy

- Upstream address must be an IP literal in RFC1918 IPv4 or IPv6 ULA space; public, loopback, link-local, multicast, unspecified and IPv4 broadcast addresses are rejected.
- Upstream port must be at least 1024 and must not be in the platform-reserved port set.
- No DNS lookup is performed for upstream addressing. This avoids DNS rebinding at the dial target.
- Route host and TLS server name must be canonical, lowercase, non-wildcard DNS names. Route hosts cannot be IP literals.
- This is syntax/range validation, **not** a replacement for authoritative inventory matching, app port policy, host firewall rules or network segmentation. A private address is not automatically a trusted service.

## Caddy candidate

Caddy receives a typed reverse-proxy candidate with:

- explicit Caddy JSON `network_proxy: { "from": "none" }` so ambient `HTTP_PROXY`/`HTTPS_PROXY` settings cannot redirect the mTLS connection;
- TLS upstream verification using the configured file CA trust pool;
- a client certificate and private key for mutual TLS;
- explicit TLS server name and handshake/read/dial timeouts;
- no `insecure_skip_verify` option;
- exact host matcher and IP-literal dial target.

The candidate hash binds the canonical route host, complete typed upstream identity, Caddy JSON and SHA-256 of the installed client private key. Key bytes are held in a zeroizing buffer and are not included in candidate JSON, logs or errors. CA and client-certificate bytes are checked against the control-plane fingerprints.

Identity files are loaded from the fixed hierarchy:

`<identity-root>/<server-uuid>/<identity-generation>/{ca.pem,client.crt,client.key}`

The root must be absolute and canonical. Directory components must be real directories and not group/world writable. Files are opened with no-follow, close-on-exec and nonblocking flags; the opened descriptor must refer to a regular bounded single-link file. The client key must have owner-only permissions. Non-Unix platforms fail closed until an equivalent descriptor-relative security implementation is added.

Caddy's upstream TLS configuration supports a file trust-pool source, a client certificate/key pair and a TLS server name. The generated JSON uses the current `ca` file-provider form rather than deprecated `root_ca_pem_files`. The `network_proxy` field uses Caddy's module inline-key JSON shape, `{ "from": "none" }`, not a bare string. This field is present in Caddy v2.10.0 and absent from the v2.9.0 HTTP transport schema. However, any future implementation using Caddy's `POST /load` activation endpoint must also avoid CVE-2026-27589: the GitHub-reviewed advisory records affected versions before 2.11.1 and patched version 2.11.1. The implementation therefore sets the minimum activation version to **Caddy v2.11.1 or newer**, not merely the schema floor of v2.10.0. See the [Caddy API documentation](https://caddyserver.com/docs/api), [Caddy JSON route schema](https://caddyserver.com/docs/json/apps/http/servers/routes/), [Caddy upstream TLS JSON fields](https://caddyserver.com/docs/json/apps/http/servers/errors/routes/handle/reverse_proxy/transport/http/tls), [Caddy file CA pool module](https://caddyserver.com/docs/modules/tls.ca_pool.source.file), and [CVE-2026-27589 / GHSA-879p-475x-rqh2](https://github.com/advisories/GHSA-879p-475x-rqh2).

## Not a promotion protocol

A `RemoteRouteCandidate` is not a proxy receipt. A JSON digest proves only which candidate was rendered. It does not prove that Caddy accepted it, that the route is active, that the agent authenticated the client certificate, or that users can reach the workload.

Before P11 deployment saga may leave `health_verified`, a later increment must provide all of the following:

1. authoritative descriptor construction from durable assignment/host/deployment state;
2. credential provisioning and remote-agent mTLS server-side authorization/revocation;
3. candidate validation against the exact installed Caddy build;
4. serialized per-proxy generation CAS and atomic prepare/commit;
5. active-config readback bound to host/app/deployment/identity generation and candidate digest;
6. live external probe evidence bound to the exact route generation;
7. rollback/compensation which proves the previous route is restored or the host is safely parked.

Until that protocol exists, `HealthVerified -> Promoted` remains blocked and both remote deploy/rollback remain disabled. No command dispatch, route apply or automatic compensation is introduced here.

## Verification boundary

The source-contract verifier checks the type boundary, policy checks, secure file handling, candidate shape, live-process version probe invariants, fail-closed Nginx behavior and documentation. Unit tests exercise version parsing, `/proc/net/tcp` listener parsing, non-loopback endpoint rejection, candidate rendering and identity file validation. Caddy unit tests use marker-only PEM fixtures to test candidate rendering and file validation; those fixtures are **not cryptographically valid certificates** and do not validate Caddy's actual TLS handshake or config acceptance. Rust tests must run in CI with the pinned toolchain, and a later G3 test must use real CA/client/server certificates and two Linux hosts before any route activation is enabled.


## P11.21 Slice 17 — Caddy configuration ownership and generation fencing

The Caddy adapter now uses one optimistic-concurrency protocol for every live route mutation:

1. `GET /config/` obtains the full active configuration and its `ETag`.
2. Every `PUT`, `PATCH` or `DELETE` issued by the Caddy adapter carries that exact value in `If-Match`.
3. A Caddy `412 Precondition Failed` is surfaced as a conflict. The adapter does not retry a stale mutation against a config it did not inspect.
4. Direct add/remove operations read the active config again and verify the resulting route state before returning success.
5. `apply_candidate` validates the full desired set and replaces the complete `srv0` server object in one `PATCH`, preserving non-Sovereign routes, rejecting hostname collisions, and avoiding a multi-request diff that could interleave with another writer.
6. The server's Caddy `@id` metadata stores `sovereign-proxy-generation-<generation>-<sha256>`. Lower generations and same-generation/different-content attempts are rejected, including after a Caddy process or Sovereign daemon restart. Same-generation/same-content retries remain idempotent.
7. After the atomic server update, the adapter reads `/config/` again and verifies the marker and every managed route's host, loopback upstream and timeout before returning success.

Caddy documents `ETag` and `If-Match` for optimistic concurrency on `/config/` writes and explicitly warns that multi-request changes can collide without synchronization. This slice uses the root config scope conservatively: unrelated external config changes may cause a 412, but they cannot be silently overwritten. `apply_candidate` itself is one Caddy config mutation, and Caddy's config update is applied atomically. See the [Caddy API concurrent config changes section](https://caddyserver.com/docs/api#concurrent-config-changes).

The route census now accepts the actual array representation returned by the Caddy API as well as legacy object-shaped fixtures. Only routes with the known Sovereign route ID, one exact host matcher, terminal reverse-proxy handler, expected field set and loopback dial target are classified as existing Sovereign-managed local routes. Host collision checks inspect every matcher and reject exact, wildcard and unknown wildcard patterns that could shadow a desired host. Unowned routes are preserved in their original relative order and placed after Sovereign exact-host routes so an earlier foreign catch-all cannot shadow a managed hostname; a hostname collision with an unowned route is a conflict, not an overwrite.

### Slice 17.1 — close the legacy mutation bypass

The first review found that ETag alone protected writes from concurrent Caddy config changes but did not protect the reconciler's logical generation: a direct `add_route` or `remove_route` could change routes after `apply_candidate` stored its generation marker. That would leave the persisted generation/digest claiming ownership of a route set that had been modified outside its intent.

The adapter now has a one-way ownership transition:

- Before `srv0` has an `@id`, `add_route`/`remove_route` are allowed only as legacy/bootstrap operations. They still require root-scope `If-Match` and active-config readback.
- Once `apply_candidate` writes the Sovereign generation marker—or an external owner has assigned another `@id`—legacy direct add/remove fail closed. Only a new, checkpointed desired generation can change routes.
- Deploy and rollback use cases no longer call `ProxyPort::add_route` directly. They wake the existing durable route reconciler after storage state changes.
- A deploy result contains an HTTPS URL only when `ProxyPort::inspect()` confirms the exact hostname and `127.0.0.1:<host_port>` upstream. Otherwise it reports `sovereign://... (proxy reconciliation pending)` or `proxy state unverified`; it does not claim traffic is already wired.

This keeps both HTTP-level optimistic concurrency (`ETag`/`If-Match`) and application-level generation ownership intact. Caddy documents ETag/If-Match as the supported mechanism for overlapping config writes and warns that multi-request changes can collide without synchronization. See the [Caddy API concurrent config changes section](https://caddyserver.com/docs/api#concurrent-config-changes).

### P11.22 Slice 18 — Nginx ownership parity

The Nginx adapter now has a separate file-backed generation and locking contract equivalent in purpose (not implementation) to the Caddy ETag/marker contract:

- Every Nginx writer (`add_route`, `remove_route`, `apply_candidate`, and `reload`) holds the same `.vhosts.lock` kernel `flock` for the complete operation. The lock is a private, single-link, no-follow file in a service-owned, non-group/world-writable config directory. The kernel releases it on process exit.
- The live Nginx file is accepted only when it has the Sovereign provenance header, positive/zero generation field, lowercase SHA-256 digest matching the exact generated body, and route count matching the parsed route set. A missing file is an empty initial state; symlinks, external files, malformed provenance and digest mismatches fail closed.
- Public `apply_candidate` requires a positive generation. Lower generations are rejected. A same-generation/same-byte candidate is idempotent; same-generation/different-bytes is a conflict. Legacy direct add/remove are restricted to generation zero and stop after the reconciler establishes its first positive generation.
- Candidate and validation files use exclusive, private creation. The exact candidate bytes are wrapped in a standalone `events {}` / `http {}` Nginx test config and passed to `nginx -t -c`; the prior implementation set `NGINX_SOVEREIGN_CANDIDATE`, but the stock Nginx config did not consume that environment variable and therefore did not actually test the staged candidate.
- The staged file is synced before atomic rename and the directory is synced after publication. If reload fails after publication, the exact prior generated file (or absence) is restored and a second reload is attempted. A failed restore/reload is returned as an explicit operational error, not treated as success.
- `inspect()` authenticates the same provenance before reporting managed routes. `reload()` takes the same lock and refuses to activate malformed or external config text.

Regression tests are authored for provenance tampering, route-count mismatch, stale and same-generation divergent candidates, lock exclusivity between adapter instances, legacy mutation takeover, and restore-after-failed-reload. These are source-level Rust tests; they have not been executed here because the Rust toolchain is unavailable. The test suite uses a fake Nginx executable for the mutation path, so it does **not** prove real Nginx syntax acceptance or process-level reload behavior. No live multi-process test, filesystem crash test, or Linux G3 test has been run.

This closes the source-level mutation bypass for both Caddy and Nginx adapters, but it did not make the Nginx adapter remote-upstream capable at the P11.22 baseline. `build_remote_candidate` was then explicitly unsupported by Nginx; P11.23 supersedes that limitation with read-only candidate generation. The Nginx candidate includes a loopback-only active-generation endpoint on reserved port 20190; `apply_candidate()` and `inspect()` require the loaded workers to return the exact generation, route-body digest and route count. This distinguishes successful signal delivery from accepted worker reload. The probe is not an external DNS/TLS reachability test and does not enable remote route promotion.


No remote mTLS candidate is activated by this slice. `build_remote_candidate` remains read-only; there is no remote proxy commit receipt, external probe receipt, or deployment-saga promotion permission. Rust compilation/tests and live Caddy G3 integration remain required.


P11.22 follow-up hardening (Slice 18): Nginx's loopback active-generation probe is not trusted solely because it returns HTTP. On Linux the adapter verifies the unique `/proc/net/tcp` listener inode and requires that inode to be held by a process whose canonical executable matches the exact root-owned, non-group/world-writable Nginx binary resolved at connect time. The inode is sampled before and after the bounded readback. `inspect()` also holds a shared cross-process configuration lock; concurrent inspections may proceed, while it remains excluded by the writers’ exclusive lock, so a file/worker pair cannot be observed mid-transaction. This process attestation requires readable Linux `/proc`; permission-denied or ambiguous process/descriptor state fails closed.


## P11.23 Slice 19 — Nginx authenticated remote-upstream candidate parity

Nginx now implements `ProxyPort::build_remote_candidate` instead of inheriting the `Unsupported` default. The builder accepts only the typed `RemoteUpstream` descriptor, validates its identities/address/port/TLS name/fingerprints, and reads the corresponding host identity generation from the configured identity root.

The candidate format is explicit in `RemoteRouteCandidate.format`:

- `CaddyJsonV1` carries the existing Caddy route JSON;
- `NginxHttpSnippetV1` carries an object with the exact Nginx `http`-context snippet in `config.text`.

The Nginx snippet uses an HTTPS upstream, explicit SNI and certificate-verification name, CA-backed `proxy_ssl_verify on`, a client certificate and private key, TLS 1.2/1.3, session reuse, and bounded connect/read/send timeouts. Nginx does not use ambient `HTTP_PROXY`/`HTTPS_PROXY` environment settings for `proxy_pass`; the candidate emits a literal IP upstream and does not introduce an application-controlled resolver. Certificate/key paths are emitted only after enforcing an absolute path and a restrictive Nginx-safe character grammar.

Identity handling mirrors the Caddy boundary: canonical identity root; real non-symlink directories that are not group/world writable; bounded PEM files opened with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`; regular single-link file checks; private-key owner-only mode; CA and client-certificate fingerprint comparison; and zeroization of private-key bytes after the digest is computed. The candidate digest binds the engine format, host, complete remote identity descriptor, rendered configuration and actual private-key digest. The private-key bytes are never included in candidate JSON or diagnostics.

**This remains candidate generation only.** It does **not** apply the candidate. Remote candidate construction is read-only and does not write `vhosts.conf`. Nginx `apply_candidate` still accepts the loopback-only `DesiredRoute` model; no remote snippet is staged, validated with the installed Nginx binary, published, reloaded or read back. There is no Nginx version/module preflight for this candidate path; any future activation must test the exact candidate against the exact protected Nginx binary and verify the loaded worker receipt. Caddy's existing candidate preflight is not an activation lease. There is still no authoritative descriptor factory, agent-side mTLS authorization/revocation, remote generation CAS/prepare/commit, active worker receipt for a remote candidate, external probe, evidence-backed rollback or compensation. Remote deploy/rollback and saga promotion remain disabled.

The Rust unit tests use marker-only PEM fixtures to test path/mode/fingerprint boundaries and candidate construction; they do not prove cryptographic certificate validity or a successful TLS handshake. Real `nginx -t` against a full installed candidate, service-user file readability, Nginx reload, mTLS against an enrolled remote agent and Linux two-host G3 acceptance remain required before activation is designed or enabled.
