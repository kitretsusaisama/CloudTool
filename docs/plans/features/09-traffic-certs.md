# 09 — Traffic completion: verification gate, cert arbitration, route policy

**Features:** F10 (traffic completion).
**Test family:** T10 (conformance matrix across both engine adapters).
**Gate:** G2.
**Depends on:** doc 01 (reconciler already runs as a job), doc 05 (cert events).

---

## 1. Current state (verified)

The route reconciler is the strongest subsystem in the tree. It has one silent
correctness bug, and three capabilities it does not have.

| Thing | State | Evidence |
|---|---|---|
| Durable route-generation reconciler | **works** — derive → checkpoint → apply → verify → credit, with backoff | `use_cases/reconcile.rs:233-330` |
| Apply is credited only if the engine **serves** it | **yes** — `live_matches` compares `inspect()` to the desired set; a mismatch refuses to credit and retries next tick | `reconcile.rs:175-195,289-292,315-330` |
| Verification scope | **engine config only** — the port's own doc says it is *"not of DNS or TLS reachability"* | `ports/proxy.rs:83-94` |
| **V3** nginx verification | **nginx routes can never be credited.** `inspect()` returns `upstream: None` while `desired_set` always carries `Some(port)` | `proxy-nginx/src/lib.rs:292-311` vs `reconcile.rs:175-195` |
| Domain verification | **does not exist.** No column, no check. Only syntactic validation | `domain/hostname.rs:49-57`; `0001_init.sql:51-58` |
| Cert challenge modes | `http-01` and `dns-01` in the DB FSM | `0026_certificates.sql:47`; `certificate.rs:144-151` |
| Cert issuance for **app** routes | **no worker.** The only `transition_certificate` caller is the renewal sweep, which only moves `Active → RenewalDue`. Nothing moves `Pending → Issuing → Issued` | `reconcile.rs:404-451` |
| Internal CA | yes — Caddy `tls internal` | `scripts/Caddyfile:38-44` |
| `sovereign-le` | certbot wrapper for **system** servers, not the app fleet | `le/src/lib.rs:8-13` |
| Route timeouts / rate limits | **not modelled.** `DesiredRoute` is `{host, upstream_port}` and nothing else | `ports/proxy.rs:139-148` |
| Shared conformance spec | **does not exist** — Caddy has unit tests plus one `#[ignore]`d Docker test; nginx has unit tests; the reconciler test uses a `MockProxy` | `proxy-caddy/tests/caddy_integration.rs:1-40`; `route_reconcile_integration.rs:35-80` |

### V3, stated plainly

The reconciler's guarantee — *never credit an engine that applied but does not
serve* — is the reason migration `0027` exists. With the nginx adapter, that
guarantee degenerates into *never credit nginx*, forever, at every tick. The
symptom is a route that is applied, serves traffic, and is still reported as
unapplied.

---

## 2. Phase 09.1 — **V3**: make `inspect()` mean the same thing in both engines

**Change.** Before adding capability, make the existing contract true for both
adapters.

**Files**

- `modify:` `crates/sovereign-proxy-nginx/src/lib.rs:292-311` — parse the
  rendered `proxy_pass`/`upstream` block and return
  `Some(port)`, matching what the renderer writes
  (`proxy-nginx/src/render.rs:172-184`).
- `modify:` `crates/sovereign-proxy-nginx/src/render.rs` — the renderer emits the
  upstream port in a form the parser can read back deterministically. The
  parser is not allowed to guess.
- `new:` a round-trip property test: `render(routes)` → `inspect()` → equals
  `routes`, for generated route sets (empty, one, many, duplicate hosts,
  unicode hosts, ports at the boundaries). **The same test runs against Caddy.**
  This is the smallest version of the conformance suite, and it is the test that
  would have caught V3.

**Exit criteria.** The round-trip property test passes for both engines; an
nginx-hosted app's route is credited (`applied_generation == generation`) within
one reconcile tick.

---

## 3. Phase 09.2 — Domain verification gate

**Change.** A route is not published until the operator can prove they control
the hostname. Today `sovereign domain add prod.example.com` routes traffic for a
domain the operator may not own — which with Caddy's internal CA means running a
TLS endpoint for someone else's name.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0036_domain_verification.sql`

```sql
ALTER TABLE domain ADD COLUMN verification_token TEXT;   -- random, per-domain
ALTER TABLE domain ADD COLUMN verified_at INTEGER;       -- NULL = unverified
ALTER TABLE domain ADD COLUMN verification_method TEXT
    CHECK (verification_method IS NULL OR verification_method IN ('dns-txt','http-01','manual'));

-- Route policy travels with the route (phase 09.3).
ALTER TABLE domain ADD COLUMN route_timeout_secs INTEGER
    CHECK (route_timeout_secs IS NULL OR route_timeout_secs BETWEEN 1 AND 3600);
ALTER TABLE domain ADD COLUMN rate_limit_rps INTEGER
    CHECK (rate_limit_rps IS NULL OR rate_limit_rps BETWEEN 1 AND 100000);
ALTER TABLE domain ADD COLUMN rate_limit_burst INTEGER;
```

- `new:` `crates/sovereign-core/src/use_cases/domain_verify.rs` — the three
  methods:
  - `dns-txt`: resolve `_sovereign-challenge.<host>` TXT and compare to the
    token. Requires a resolver dependency; if none is available the method is
    reported unavailable rather than silently skipped.
  - `http-01`: fetch `http://<host>/.well-known/sovereign-challenge/<token>`
    through the **proxy**, which proves both DNS and proxy reachability in one
    step.
  - `manual`: the operator asserts it; the assertion is audited and can be
    revoked.
- `modify:` `crates/sovereign-core/src/use_cases/reconcile.rs` — the **derive**
  step excludes unverified domains. The route is not generated, so it is not
  applied, so it does not serve. Enforcement lives in the derive, not in the
  apply, because a route that is generated and then filtered is a route that
  leaks in a future refactor.
- `modify:` `crates/sovereign/src/commands_domain.rs` — `domain add` writes the
  row **unverified** and prints the exact instructions; `domain verify <host>
  [--method …]`; `domain show <host>` prints state, method and timestamp.
- `modify:` `crates/sovereign/src/commands_domain.rs:134-162` — the current
  order (push the route to the proxy, then write the DB) is replaced by
  *write the row, let the reconciler apply it*. The CLI never talks to the proxy
  directly; that is the second writer this product must not have.
- **Existing rows**: migration sets `verified_at = created_at` and
  `verification_method = 'manual'` for every row that already exists, so an
  upgrade does not take a working install's domains offline. The doc states this
  explicitly because it is the one place a security gate is bootstrapped rather
  than enforced.

**Exit criteria.** An unverified domain never appears in the applied route set
(asserted against the proxy's observed state); `domain verify --method dns-txt`
succeeds against a wiremock DNS fixture and fails on a mismatched token;
upgrading an install with existing domains keeps them serving.

---

## 4. Phase 09.3 — Route policy: timeouts and rate limits

**Change.** Two fields the operator actually needs at 3am, rendered by both
engines.

**Files**

- `modify:` `crates/sovereign-core/src/ports/proxy.rs:139-148` — `DesiredRoute`
  gains `timeout_secs: Option<u32>` and `limit: Option<RateLimit { rps, burst }>`.
- `modify:` `crates/sovereign-proxy-caddy/src/lib.rs:208-216` — render
  `reverse_proxy … { transport http { dial_timeout … read_timeout … } }` and
  Caddy's `rate_limit` directive when available, otherwise a documented
  "unsupported on this engine" result rather than a silent drop.
- `modify:` `crates/sovereign-proxy-nginx/src/render.rs:172-184` — render
  `proxy_read_timeout`/`proxy_send_timeout`/`proxy_connect_timeout` and
  `limit_req zone=… burst=… nodelay`, with a `limit_req_zone` declaration emitted
  once per (rps, burst) pair.
- `modify:` `reconcile.rs:175-195` — `desired_set` includes the policy fields, so
  a changed timeout is a *generation change* that the reconciler applies and
  verifies like any other.

**Exit criteria.** A route with `rate_limit_rps = 10, burst = 20` returns 429 on
the 31st request in a second on **both** engines; changing a timeout bumps the
generation and is credited only after `inspect()` reports it.

---

## 5. Phase 09.4 — Cert arbitration for the app fleet

**Change.** The app-fleet cert inventory gets an issuer. Today only the *system*
vhosts have one (`sovereign-le`), and the app fleet silently relies on Caddy's
internal CA — fine for a LAN, wrong for the public internet, and invisible
either way.

**Files**

- `new:` `crates/sovereign-core/src/use_cases/cert_issuance.rs` — the worker that
  actually walks the FSM:

| Transition | Trigger |
|---|---|
| `Pending → Issuing` | the resolver picks a mode (§below) and claims the certificate |
| `Issuing → Issued` | the issuer returned material; `set_certificate_material` validates chain/coverage/key |
| `Issuing → Failed` | a classified failure (`permanent`: bad DNS, CAA refusal; `retryable`: rate limit, timeout) |
| `Active → RenewalDue` | exists (`reconcile.rs:404-451`) |
| `RenewalDue → Issuing` | the same worker |

- `new:` `crates/sovereign-core/src/domain/cert_arbitration.rs` — the mode
  decision, as a pure function (so it is testable without a CA):

| Situation | Mode |
|---|---|
| the operator configured a DNS provider for the zone | `dns-01` |
| port 80 is reachable from the internet for this host | `http-01` |
| neither | `internal` — Caddy's internal CA — **and the certificate is marked `internal`, not `valid`**, so the dashboard can say so |

  The third row is the honest one. Today the product does the third everywhere
  and does not distinguish it from the first two.
- `modify:` `crates/sovereign-core/src/ports/certificates.rs:98-104` — the port
  claims material is validated; make `set_certificate_material` do it (chain
  parses, key matches, host is covered, `not_after > now`), and reject otherwise.
- `modify:` `crates/sovereign-core/src/domain/certificate.rs` — add
  `issuer_kind: Internal | Acme`; the dashboard and doctor read it.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — register `certs.renew` to run
  `cert_issuance` (not only the sweep). The job kind already exists; its
  handler grows.

**Exit criteria.** A host with no reachable port 80 and no DNS provider gets an
`internal` certificate and the dashboard says `internal`, not `valid`; a host
with a DNS provider gets an ACME certificate and the renewal sweep drives it
back through the same FSM; `set_certificate_material` rejects a mismatched key.

---

## 6. Phase 09.5 — T10, the conformance matrix

**Change.** One table-driven spec, run against both engines. The spec is the
contract; an adapter that cannot satisfy a row is a documented
`Unsupported` return, not a silent difference.

**Files**

- `new:` `crates/sovereign-core/tests/traffic_matrix.rs` — the spec as data
- `new:` `crates/sovereign-proxy-caddy/tests/conformance.rs`
- `new:` `crates/sovereign-proxy-nginx/tests/conformance.rs`

Rows:

| Row | Asserted |
|---|---|
| empty route set | renders an engine-valid config and inspects to an empty set |
| one route | round-trip equality |
| duplicate host, different upstream | last-writer-wins is **refused** at derive time, not at render time |
| reserved port | refused with `ensure_upstream_port_allowed` |
| non-allowlisted published port | refused (doc 08) |
| host with a trailing dot / uppercase | normalised identically by both |
| unicode host | refused, or punycoded — one behaviour, both engines |
| timeout change | generation bump, credited after inspect |
| rate limit | both engines express it or both report `Unsupported` |
| unknown host | the engine's default response is documented and tested |
| cert swap (internal → ACME) | the rendered config changes and is credited only after `inspect` |
| config reload failure | `inspect()` reports the **old** generation; the reconciler does not credit |

**Exit criteria.** Both conformance suites are in CI against the real engines
(containerised, not mocked); a row that an engine cannot satisfy is an explicit
`Unsupported` with a test asserting that it is explicit.

---

## 7. What this document deliberately does not do

- In-process ACME (no external certbot). Deliberate deferral.
- Wildcard certificates beyond what a DNS-01 provider naturally supports.
- HTTP/3, gRPC-specific routing, WebSocket-specific tuning — whatever the engine
  does by default is the product's behaviour.
- A third proxy engine.
