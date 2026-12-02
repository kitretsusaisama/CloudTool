# Sovereign Application Runtime — Production Master Plan

Status: PLANNING ARTIFACT (no implementation performed as part of this plan).
Date: 2026-10-24. Repository state audited: `main` at `e0d896e` plus a large
uncommitted working tree (~100 files) that includes the P0 traffic/hosting
work and the new P1 route-reconciler (see §2.4 for exactly which working-tree
code this plan treats as "existing").

Evidence labels used throughout: **[FACT]** verified by reading code/tests/migrations
in this repository, **[INFERENCE]** reasoned from verified code, **[RECOMMENDATION]**
proposed work, **[ASSUMPTION]** taken as true without proof, **[UNRESOLVED]**
question requiring investigation or a product decision. Citations are
`path:symbol` or `path:line`. External claims carry URLs.

---

## 1. Executive assessment

Sovereign is a Rust workspace of 22 crates implementing a single-binary,
SQLite-backed, CLI-first self-hosted application platform with a genuinely
clean hexagonal core. **[FACT]** The port/adapter split is real, not
aspirational: `sovereign-core` is adapter-free, adapters are one-crate-per
technology (`crates/sovereign-runtime-docker`, `-proxy-caddy`,
`-proxy-nginx`, `-secrets-age`, `-storage-sqlite`, …), and the composition
root (`crates/sovereign/src/commands_daemon.rs:build_app_state`) is the only
place they meet.

The strongest existing foundations:

- **Deployment FSM enforced at a single storage choke point**
  (`crates/sovereign-storage-sqlite/src/deployment.rs:89-95`) with
  property-based transition tests — no caller can forge a state change.
  **[FACT]**
- **Append-only audit** via SQLite `RAISE(ABORT)` triggers, with tests. **[FACT]**
- **Optimistic concurrency (`version` CAS) on domain rows**, exhaustively
  tested (`crates/sovereign-storage-sqlite/tests/` scope/rollback tests). **[FACT]**
- **Secrets envelope**: AGE-X25519 per-secret re-encryption of an age
  recipient chain, Argon2id-wrapped master key, bounded KDF parameters
  (`crates/sovereign-secrets-age/src/wrapped.rs:150-160`). **[FACT]**
- **Traffic subsystem (P0/P1, working tree)**: typed route model, two
  conformant proxy engines with candidate-validate-then-apply semantics,
  cert inventory FSM (migration 0026), and a durable route-generation
  reconciler (migration 0027, `crates/sovereign-core/src/use_cases/reconcile.rs`)
  that never credits an engine that "applied" but does not serve. **[FACT]**
- **Real CI gates**: fmt/clippy `-D warnings`/deny/audit, a state-transition
  benchmark *gate*, an enforced 80 % line-coverage floor on the storage
  adapter, a 25 MB musl binary budget, and distro-run smoke tests
  (`.github/workflows/ci.yml`). **[FACT]**

The platform is **not production-ready**, and the gaps are concentrated, not
diffuse:

1. **A working native deploy writes decrypted secrets, world-readable, into
   `/etc/systemd/system/sovereign-{app}.service` as plaintext `Environment=`
   lines** (`crates/sovereign-systemd/src/native.rs:177,241,245`). This
   violates the product's own invariant 8 and is the single most severe
   verified defect. **[FACT]**
2. **Authentication authorizes nothing**: the HTTP middleware accepts any
   valid token as full operator; scopes/roles are ignored on
   `/agent/servers`, `/dashboard`, `/metrics`; `rbac::from_str_loose`
   defaults unknown actors to `Operator` (Owner bypass); `app.owner`
   tenancy is never enforced; disabled users keep working tokens.
   **[FACT]** (detailed in §13)
3. **Self-update trusts a single manifest endpoint**: SHA-256 is compared
   against a field of the *same* manifest being trusted (`sovereign-update`),
   while CI already produces cosign keyless signatures that nothing
   verifies. A manifest endpoint compromise = arbitrary binary as root.
   **[FACT]**
4. **Backup prune is broken on any real database**: `prune` issues
   `DELETE FROM audit_event` (`crates/sovereign-storage-sqlite/src/backup.rs:177`)
   against the append-only trigger — delete/prune fail closed, meaning
   retention silently cannot run. **[FACT]**
5. **Migration 0008/0015 destructive DROP/recreate of populated tables is
   guarded only by a `PRAGMA foreign_keys` statement that is a no-op inside
   a migration transaction** — upgrades on non-empty databases can abort or
   silently lose FK enforcement; no upgrade-with-data test exists. **[FACT]**
6. **Orchestration is ad hoc**: prober, reconciler, and webhook paths each
   hand-roll supervision; there is no durable job/lease/idempotency substrate
   (deploy leases in migration 0024 are the one seed). Everything the mission
   lists (polling, automations, outbound webhooks, fleet ops, cert issuance)
   would otherwise become a sixth bespoke worker. **[INFERENCE from §6–§8]**
7. **Docker runtime applies no resource or network isolation** — only port
   bindings; no memory/CPU/pids/limits, all apps share the bridge network
   (`sovereign-runtime-docker`). **[FACT]**

Verdict: preserve the architecture; it is right for the product. The path to
production is ~4 prioritized stages: **Stage 0** (stop the bleeding: secret
leak, authz model, update trust, prune/migration hazards), **Stage 1** (one
durable orchestration engine on the existing SQLite, at-least-once +
idempotency + leases generalized from migration 0024), **Stage 2** (deployment
platform completion: git polling, webhook dedup, build pipeline as
orchestrated jobs, Docker isolation), **Stage 3** (fleet/cloud reality:
replace the enrollment stub with the same job engine speaking over an
authenticated agent channel). **[RECOMMENDATION]**

---

## 2. Verified product and repository scope

### 2.1 What the product claims to be

Product proposition per README and `crates/sovereign/llms.txt`: "Run your own
cloud on your VPS, hardware, or air-gapped network — one binary, one SQLite
file, one CLI." **[FACT]** that is what the code largely delivers for the
single-host Docker-and-native runtime; fleet/cloud claims are not delivered
(§14).

### 2.2 Workspace inventory **[FACT]**

- 22 crates under `crates/` (workspace `Cargo.toml` `members` list):
  `sovereign` (binary: CLI + daemon HTTP + composition root),
  `sovereign-core` (domain/ports/use-cases), adapters
  `sovereign-runtime-docker`, `sovereign-proxy-caddy`,
  `sovereign-proxy-nginx`, `sovereign-secrets-age`,
  `sovereign-storage-sqlite`, `sovereign-backup`, `sovereign-notify`,
  `sovereign-observability`, `sovereign-proto`, `sovereign-doctor`,
  `sovereign-update`, `sovereign-systemd`, `sovereign-le`,
  `sovereign-pack`, `sovereign-git`, `sovereign-chatops`,
  `sovereign-auth`, `sovereign-cloud`, `sovereign-tui`, `sovereign-ui`.
- Pinned deps (workspace `[workspace.dependencies]`): tokio 1.52, axum 0.8,
  sqlx 0.8 (sqlite-rustls), age 0.11, argon2 0.5, bollard 0.18, ratatui
  0.30, proptest 1, wiremock 0.6. Release profile: `opt-level="z"`, fat LTO,
  `panic="abort"`, stripped. **[FACT]**
- Migrations 0001–0005, 0007–0009, 0014–0027 present (22 files; 0006,
  0010–0013 never existed — gaps are real, sqlx numbering is not
  contiguous). 19 tables + the working-tree 0027 singleton. **[FACT]**
- CI: `.github/workflows/{ci,fuzz,release,security-audit}.yml`. Fuzz:
  3 targets with corpora of 177/118/1302 files. Scripts:
  `scripts/cx22-quickstart.sh`, `scripts/verify-distros.sh` (README
  references more paths than exist — see §3).
- Docs: README, `crates/sovereign/llms.txt`, `docs/architecture.md` (stale),
  `docs/architecture-v2.md` (code-true), `docs/phase-00-mvp.md`,
  `docs/phase-0.6.md`, `docs/phase-01/02/03` (V1/V1.5/V2),
  `docs/tech-stack.md`, ADR directory, `docs/delta/`, `vex/`, root
  research/persona `.md` files.

### 2.3 Interfaces actually shipped **[FACT]**

- CLI: `crates/sovereign/src/cli.rs` (~1168 lines, `pub enum Cmd` at :84) —
  app/deploy/rollback/secret/user/token/domain/cert/route/server/backup/
  update/doctor/daemon/chatops command families.
- Daemon HTTP: 8 authenticated/public route groups (agent, dashboard,
  metrics, health, OIDC callbacks, enroll, webhook, api-token middleware) —
  `crates/sovereign/src/daemon.rs`, `daemon_oidc.rs`.
- TUI (`sovereign-tui`, ~600 lines) and web UI (`sovereign-ui`, ~690 lines)
  exist and are thin readers over daemon/state.
- `sovereign-proto` is plain REST/JSON DTOs, not protobuf **[FACT]** —
  name is misleading documentation-wise.

### 2.4 Working-tree code this plan treats as existing

The tree at audit time contains uncommitted P0/P1 traffic work that later
implementation goals must not rediscover or duplicate **[FACT, with test
status honestly recorded]**:

- `crates/sovereign-core/src/ports/proxy_state.rs` — `RouteState`,
  `ProxyStatePort` (generation monotonicity contract).
- `crates/sovereign-storage-sqlite/migrations/0027_route_state.sql` —
  singleton `proxy_route_state (id INTEGER PRIMARY KEY CHECK (id = 1),
  generation, desired_json, applied_generation, updated_at)`.
- `crates/sovereign-storage-sqlite/src/proxy_state.rs` — adapter impl with
  `WHERE generation <= ?` guards.
- `crates/sovereign-core/src/use_cases/reconcile.rs` —
  `RoutingReconciler` (derive → checkpoint → apply → verify-via-`inspect()`
  → credit, backoff loop, cert-renewal sweep) and its daemon wiring in
  `commands_daemon.rs` (gated on proxy presence, shares the prober
  `CancellationToken`).
- `crates/sovereign-storage-sqlite/tests/route_reconcile_integration.rs` —
  11 tests, all passing when run targeted
  (`cargo test -p sovereign-storage-sqlite --test route_reconcile_integration`).
- **Verification limitation [FACT]**: full-workspace `cargo test` was not
  re-run for this subsystem — the dev disk filled during linking
  (LNK1318/PDB exhaustion; workspace `Cargo.toml` `[profile.dev]` comment
  documents the same failure class). Re-verification is a Stage-0 gate in §22.

---

## 3. Documentation-to-code traceability

Method: every material doc claim was followed to an entry point, use case,
port/adapter, table, and test where they exist. Full findings; classified per
mission taxonomy.

### 3.1 README / llms.txt **[FACT]**

| Claim | Reality | Classification |
|---|---|---|
| README marks OIDC and multi-host fleet "Not started" | OIDC **shipped** (`daemon_oidc.rs`, Google+GitHub); server CRUD **shipped** (`commands_server.rs`) | DOCUMENTED-AS-MISSING, IMPLEMENTED |
| README: deploy `--strategy rolling` | parser only accepts `recreate`/`bluegreen` | DUPLICATED/CONFLICTING (doc wrong) |
| `backup verify --restore-to` scratch restore | not in `cli.rs` | DOCUMENTED, NOT IMPLEMENTED |
| Doctor "21 checks" | matches code; other docs say 18/10 | CONFLICTING docs |
| llms.txt | current with code | VERIFIED |

### 3.2 Architecture docs **[FACT]**

- `docs/architecture.md`: design-era fiction — cites nonexistent crates,
  bcrypt (code uses argon2id), a fake REST catalog (~40 endpoints vs 8 real
  route groups). Must be superseded in-docs by
  `docs/architecture-v2.md`, which is code-true.
- ADR backlog stale: 0016/0023 marked "planned" but shipped; ADR-0014
  (sovereignty CI gate) has no implementation.

### 3.3 Phase plans **[FACT]**

- `phase-00-mvp.md` F1–F10: substantially shipped. F8b continuous health +
  auto-rollback: the prober exists **and is now started** by the daemon
  (`ProberSupervisor` wired in `commands_daemon.rs`, regression-tested in
  `auto_rollback_integration.rs`). F2/F3 gates are enforced in CI (§2.2).
- `phase-0.6.md` S1–S6: mostly shipped, incl. S3.7 OIDC.
- `phase-01/02/03` (OPA policies, ML anomaly, log shipping, Ed25519 audit
  chaining, export/import, incident/compliance commands): **not
  implemented** — no code found. These are V1+ ambitions, consistent with
  status; this plan re-prioritizes them (several should be DEFER, §25).

### 3.4 Blueprint invariants vs code (working tree) **[FACT]**

Traffic & Hosting V0.6+ blueprint invariants: (1) checkpoint-before-attempt —
enforced by `save_desired_routes` preceding delivery in
`use_cases/reconcile.rs`; (4) one serving cert per hostname set per server —
enforced by partial unique index in migration 0026; (5) failed delivery
keeps working config — engines return error before touching live config
(`ProxyPort::apply_candidate` contract, `ports/proxy.rs`); (8) no
secrets/keys/DNS creds in SQLite/logs — **violated** by the native-runtime
plaintext unit leak (§13) and notify-channel plaintext (§15). **[FACT]**

### 3.5 Un-traceable / not investigated **[FACT / UNRESOLVED]**

- `docs/delta/`, `vex/`, root `Research-*.md`, `persona-*.md` were skimmed
  for contradictions but not line-by-line audited; treat as low-trust
  marketing/research prose. **[ASSUMPTION]** they add no requirements.
- Cloud-provider shorthand docs → code: verified as stubs (§14).

---

## 4. Crate / module architecture map

### 4.1 Actual dependency direction **[FACT]**

```
                         sovereign (bin: CLI + daemon + composition root)
                            |  uses every adapter crate
        +---------+---------+---------+----------+
        |         |         |         |          |
   core-adjacent adapters:  storage-sqlite, runtime-docker, proxy-caddy,
   proxy-nginx, secrets-age, backup, notify, observability, proto, doctor,
   update, systemd, le, pack, git, chatops, auth, cloud, tui, ui
        |                 |
   sovereign-core   sovereign-auth (storage/auth shared by chatops path)
   (domain, ports,
    use_cases,
    state, error,
    actor, rbac)
```

- Dependency direction is strictly inward: adapters depend on core; core
  depends on nothing in the workspace. **[FACT]** Verified across all
  `crates/*/Cargo.toml`.
- `sovereign-storage-sqlite` doubles as the impl of `StoragePort`,
  `ProxyStatePort`, `CertificateStorePort`, and (via `sqlite_store.rs:24-33`)
  ad-hoc chatops tables created **outside** the migration set — a boundary
  leak: schema that migrations don't know about. **[FACT]**

### 4.2 Structural findings and classification

| # | Finding | Evidence | Class |
|---|---|---|---|
| A1 | `StoragePort` is a god-port: 88 async methods spanning apps, deployments, domains, certs, users, tokens, audit, servers, ssh keys, join tokens, secrets meta, updates | `sovereign-core/src/ports/storage.rs` | REFACTOR (split by aggregate; mechanical, adapter already split per-file) |
| A2 | FSM transition logic lives in storage (`deployment.rs:89-95`) — choke point is a *strength* (single enforcement) but mixes domain rule with persistence | **[FACT]** | PRESERVE + HARDEN (move legality predicate to domain, keep CAS in adapter) |
| A3 | Composition root `build_app_state` has 9 construction sites/tests and returns tuples growing with features (now `Option<(AppState, bool, Arc<SqliteState>)>`) | `commands_daemon.rs` | EXTEND carefully (introduce a builder before adding port #5) |
| A4 | `AppState` optional ports (`proxy/secrets/backup: Option<…>`) mean every use case re-narrows; absence-of-capability isn't typed | `sovereign-core/src/state.rs` | INFERENCE: acceptable now; revisit when orchestrator lands |
| A5 | Duplicated lifecycle patterns: prober supervisor, reconciler loop, webhook handling each hand-roll spawn+cancel+backoff | `use_cases/auto_rollback.rs`, `use_cases/reconcile.rs`, `daemon.rs` | EXTEND → unify via §8 engine |
| A6 | CLI dispatch (`commands.rs`) bypasses RBAC in several families (`commands_user.rs`, `commands_token.rs`: `let _ = _token;`) | **[FACT]** | HARDEN (P0) |
| A7 | `sovereign-proto` name vs content (JSON DTOs) | §2.3 | PRESERVE code, fix docs |
| A8 | Feature flags: essentially none; capability is runtime-conditional (Docker reachable? proxy configured?) | workspace manifests | PRESERVE |
| A9 | `sovereign-git` not linked into the binary (`lib.rs:6-11`) — crate exists, zero call sites in `sovereign` | **[FACT]** | EXTEND (wire in §11) |
| A10 | Error contract: single `AppError` enum mapped to exit codes (`exit::AppExit`) and HTTP status; consistent | core `error.rs`, `output.rs` | PRESERVE |

## 5. Existing capabilities and evidence matrix

Class key: **VI** verified implemented · **VI-nv** implemented, guarantee not
fully verified · **PI** partially implemented · **DNI** documented, not
implemented · **BU** broken or unsafe · **C** conflicting/duplicated ·
**I** not investigated.

| Capability | State | Primary code | Persistent state | Evidence (tests) |
|---|---|---|---|---|
| App CRUD + optimistic concurrency | VI | core `use_cases`, storage `app.rs` | `app` (0001+) | storage tests, CAS conflict tests **[FACT]** |
| Docker deploy (recreate/bluegreen) | VI-nv | `runtime-docker`, `commands_deploy` | `deployment` FSM | mock-runtime integration tests; **no real-Docker e2e in CI** |
| Native .sov deploy | **BU** (secrets leak) | `commands_deploy`, `sovereign-pack`, `systemd/native.rs` | units on disk | `archive.rs` traversal tests; leak untested (§13) |
| Rollback (manual) | VI | storage transition + `deploy` rollback path | deployment rows | proptests on FSM **[FACT]** |
| Auto-rollback prober + supervisor | VI (Docker only) | `use_cases/auto_rollback.rs`, wired `commands_daemon.rs:246-261` | audit `Rollback` | `auto_rollback_integration.rs` 7 tests **[FACT]**; native deploys get no prober **[FACT]** |
| Health probe at deploy | PI | `runtime-docker` healthcheck | — | single probe; `DEFAULT_HEALTH_TIMEOUT` unused **[FACT]** |
| Route management (typed, 2 engines) | VI-nv | `ports/proxy.rs`, caddy `lib.rs` (480 L), nginx `lib.rs`+`render.rs` | routes tables (0026-era) | engine unit tests; conformance pair test exists; **disk-blocked full re-run** (§2.4) |
| Reserved-port/SSRF upstream guard | VI | `ports/proxy.rs:ensure_upstream_port_allowed` (2019/20190/2375/2376/7878/7879/8443) | — | exhaustive scope tests (commit c389145) **[FACT]** |
| Durable route reconciliation (P1) | VI-nv | `use_cases/reconcile.rs`, 0027 | `proxy_route_state` | 11/11 targeted integration tests **[FACT]** |
| Cert inventory + renewal FSM | VI | migration 0026, `ports/certificates.rs`, renew sweep in `reconcile.rs` | `certificates` | 0026 constraints; sweep test **[FACT]** |
| Managed ACME (staged via certbot) | PI | `sovereign-le/certbot.rs` (820 L), `dns.rs`, `webroot.rs` | — | unit tests present; end-to-end issuance vs LE staging unverified **[I]** |
| Caddy-native `tls internal` | VI | caddy adapter config | — | working-tree P0 **[FACT]** |
| Users/passwords (argon2id 64MiB/t3/p1) | VI | `sovereign-auth`, daemon login | `user` (0019+) | auth tests incl. timing-equalization (daemon.rs:461,62) **[FACT]** |
| API tokens (SHA-256, expiry) | VI auth / **BU** authz | daemon.rs:231-236 | `api_token` | expiry enforced; scopes ignored by middleware **[FACT]** (§13) |
| RBAC roles/scopes model | VI model / **BU** enforcement | core `rbac.rs`, `actor.rs` | — | exact-scope tests exist; `from_str_loose` default-Operator **[FACT]** |
| OIDC (Google/GitHub) | PI | `daemon_oidc.rs` | pending state in mem | PKCE google-only; **no JWT aud/iss/nonce validation** (userinfo-over-TLS) **[FACT]** |
| Secrets envelope (age+X25519+argon2id wrap) | VI | `secrets-age/wrapped.rs:150-160` | `secret` + partial-uniq (0005:50) | wrapped tests; referenced `age_integration.rs` **missing** **[FACT]** |
| Secret status FSM (Retired→Active blocked) | **BU** | storage `secret.rs:176-214` | — | set_status path does not enforce FSM **[FACT]** |
| Git webhook HMAC ingest | VI ingest / PI action | `sovereign-git/webhook.rs:127-141,302-418` | — | constant-time, fail-closed tests; **no dedup/replay cache, not wired to deploy** **[FACT]** |
| Git polling | DNI | — | — | no scheduler anywhere |
| Deploy leases | VI (Docker-gated) | migration 0024 CAS columns, `reconcile_on_start` | `deployment` | stale-lease 900s; interrupted rows closed at boot **[FACT]** |
| Server registry CRUD | PI | `commands_server.rs`, 0019 join tokens | `server` | CRUD tested; enroll endpoint "V1.0 stub" **[FACT]** |
| Remote exec / fleet ops | DNI | — | — | SSH crate = key registry only, private keys **plaintext** (`ssh_key.rs:29-39`) **[FACT]** |
| Cloud providers | Hetzner VI / rest DNI | `sovereign-cloud` | — | token zeroized on Drop; AWS/Azure/GCP/DO/Oracle/Linode stubs; shorthands fabricate `label.example-<provider>.com` **[FACT]** |
| ChatOps Telegram | VI | `sovereign-chatops` | chatops tables (non-migration!) | binding, per-user persistent 10/hr rate limit, confirm FSM, RBAC readonly-cannot-execute **[FACT]** |
| Notifications (10 channels) | PI | `sovereign-notify/channels.rs` | `notifier` config JSON | fire-and-forget, **zero tests**, plaintext bot tokens in `config_json` **[FACT]** |
| Backups (VACUUM INTO + filesink) | **BU** prune | storage `backup.rs:177` | `update_history`, files | prune `DELETE FROM audit_event` aborts on append-only trigger **[FACT]**; master key not included **[FACT]** |
| Self-update | **BU** trust | `sovereign-update` | `update_history` | SHA-256 vs same-manifest field; cosign sigs from CI never verified **[FACT]** |
| Doctor | PI | `sovereign-doctor` (21 checks) | — | basic level only; standard/full/paranoid stubs **[FACT]** |
| Metrics/logs/health | VI-nv | `sovereign-observability`, daemon `/health`,`/metrics` | `app_metric` | /health liveness-only, no readiness; /metrics bearer gate untested **[FACT]** |
| TUI / web UI | VI-nv | `sovereign-tui` (~600 L), `sovereign-ui` (~690 L) | — | compile + manual; no UI tests **[I]** |
| OpenAPI/llms.txt drift | PI | `sovereign-proto`, llms.txt | — | llms.txt current; OpenAPI catalog vs 8 real routes conflict (§3.2) |

## 6. Existing tests and unverified guarantees

### 6.1 What is genuinely covered **[FACT]**

- FSM legality: proptests snapshot transition relations of all 6 domain FSMs
  (commit fd06e66); storage choke-point tests.
- RBAC scope math: exhaustive scope tests (commit c389145) — but they test
  the *model*, not the *middleware path* (the hole is the path).
- Route reconciler: 11 integration tests covering checkpointing, drift,
  lying-engine refusal, reserved ports, archived skip, renewal sweep
  (`route_reconcile_integration.rs`) — targeted run only (§2.4 caveat).
- Auto-rollback: supervisor start/stop/regression + threshold tests
  (`auto_rollback_integration.rs`).
- .sov archive: path traversal + symlink rejection tests
  (`sovereign-pack/src/archive.rs:113-121`); 3 fuzz targets w/ corpora
  (177/118/1302 files) — but **extract** path is unfuzzed and hardlinks are
  not rejected **[FACT]**.
- Audit triggers, singleton CHECK patterns, partial-unique indexes: storage
  tests + 80 % coverage gate in CI.
- ChatOps: rate-limit-survives-restart, confirm FSM, role tests.
- `cargo bench -p sovereign-storage-sqlite --bench state_transitions` is a
  hard CI gate (<1 µs per transition) **[FACT]**.

### 6.2 Guarantees the docs/roadmap promise that tests do NOT establish

1. **Tenant isolation** — no test creates two owners and asserts cross-access
   denial; enforcement itself is absent (§13). **[FACT]**
2. **Token revocation / disable semantics** — untested; broken in code.
3. **Upgrade-with-data** — no test opens a populated DB at an old migration
   and runs `sqlx::migrate!` forward; 0008/0015 hazards unexercised (§17).
4. **Real end-to-end deploy** — Docker path is mock-only ("real-Docker e2e
   queued for Hetzner CX22" per test header). Native path e2e untested for
   secret handling.
5. **Backup→restore→run cycle** — `verify` exists; restore-to-scratch is
   documented but not implemented; no drill test.
6. **Self-update integrity** — no signature-verification test; the trust
   loop (manifest→hash) is self-referential.
7. **ACME issuance under rate limits / challenge propagation** — LE crate
   unit-tested against fakes at best; `[I]` beyond that.
8. **Secrets never in logs/API** — redaction is asserted in `sovereign-proto`
   summary tests (real), but the systemd-unit leak shows the invariant has
   no systemic test (e.g. scanning a deploy's disk output).
9. **Concurrency at SQLite** — single-writer assumption untested under
   orchestrator fan-out (N workers × `pool` writes); no BUSY-retry policy
   found in storage adapter **[FACT: absence of retry wrapper]**.
10. **Crash recovery mid-operation** — only deploy-lease `reconcile_on_start`
    exists; no crash-injection harness.

---

## 7. Critical architectural weaknesses

Ranked by blast radius. Each: defect → evidence → why it is architectural
(not a one-liner) → disposition.

**W1. Plaintext secrets on disk in the native runtime path.**
`sovereign-systemd/src/native.rs:177,241,245` writes `Environment=K=V` into
`/etc/systemd/system/sovereign-{app}.service`, no chmod (default 0644), and
the in-memory `Vec` of decrypted values is never zeroized despite doc claim
(`commands_secret.rs:145-148`). Any local user or compromised app reads every
tenant's secrets; backups of `/etc` leak them too.
Disposition: HARDEN (§13 design: `EnvironmentFile=` with 0600 root-only, or
`LoadCredential=`; see trade-off). **[FACT]**

**W2. Authentication ≠ authorization; no tenancy.**
Middleware treats any valid token as platform operator; scopes/roles unread
on agent/dashboard/metrics routes; `rbac::from_str_loose` → `Operator`
default for unknown actors; `app.owner` never checked; disable ≠ revoke
(`disabled_user` enforced only on the OIDC path, `daemon_oidc.rs:584-625`);
login mints scope `"api"` which isn't a valid `Action`; CLI user/token
commands drop the token (`let _ = _token;`). One model, five enforcement
points missing. Disposition: HARDEN as one P0 program (§13). **[FACT]**

**W3. Update trust is self-referential.**
`sovereign-update` compares download SHA-256 against `checksum` field of the
same `manifest.json`; `sig_url` fields exist but are never verified, while
release CI already cosign-signs binaries+tarballs keyless-OIDC
(`.github/workflows/release.yml`). Endpoint compromise → root RCE via
self-update. Disposition: HARDEN (§15): verify cosign signature with
pinned identity (repo + org), keep checksum as secondary. cosign
verification semantics:
https://docs.sigstore.dev/cosign/verify/. **[FACT]**

**W4. Retention can't run; growth is unbounded.**
Prune path issues `DELETE FROM audit_event` (`backup.rs:177`) which the
append-only `RAISE(ABORT)` trigger rejects → `delete_backup`/`prune_backups`
fail on any real DB. Independently, `audit_event`, `app_metric`,
`notifier_event`, `join_token`, `certificate_operations`, `update_history`
have no retention job. The append-only *evidence* invariant conflicts with
naive DELETE: the fix is an architecture choice (archive-then-drop with
signed manifest, or attest-and-truncate gate), not a query tweak.
Disposition: REFACTOR small (§15/§17). **[FACT]**

**W5. Migration hazard on populated databases.**
`PRAGMA foreign_keys` inside migration transactions (0005, 0008) is a
documented no-op (https://www.sqlite.org/pragma.html#pragma_foreign_keys:
"changing this setting… is a no-op" inside a transaction), while 0008:42 /
0015 drop-and-recreate `app`/`server` rows that FKs reference; behavior
differs from intent on populated DBs. No upgrade-with-data test exists.
Forward-only policy means we cannot edit 0008; fix = new guard migrations +
preflight in update path (§17, §23). **[FACT]** (no-op semantics),
**[INFERENCE]** (exact abort-vs-succeed outcome per data shape — requires the
§20 drill to pin down).

**W6. No durable job substrate → each subsystem invents its own half-life.**
In-memory-only state today: login throttle, OIDC pending map, webhook dedup
(absent entirely), notification retries (absent), poller schedules
(absent). Crash between intent and effect is unrecoverable for everything
except deployments (0024 leases). This is *the* missing architectural layer
for §11/§14/§16 ambitions. Disposition: EXTEND with §8 engine.
**[FACT: absence verified by search for job/queue tables & spawn patterns]**

**W7. Docker runtime has no isolation envelope.**
`runtime-docker` sets only `port_bindings`: no memory/CPU/pids limits, no
user namespace, no dedicated network, `--privileged`-adjacent capability
defaults, all apps on shared bridge → one app reaches every other app's
plaintext ports and can exhaust host. bollard `HostConfig` supports all of
it (https://docs.docker.com/reference/api/engine/). Native units are
hardened (`NoNewPrivileges`, `ProtectSystem=strict`) but lack
`MemoryMax/CPUQuota/TasksMax/DynamicUser=`. Disposition: HARDEN (§10).
**[FACT]**

**W8. Health verification is one-shot at deploy; only Docker is probed
continuously.**
`DEFAULT_HEALTH_TIMEOUT` unused; prober covers Docker-current-deployment
inventory only; native deploys get no prober; single probe ⇒ "Healthy"
status overclaims. Disposition: EXTEND (§10, §12). **[FACT]**

**W9. Fleet is a façade.** `enroll` returns "V1.0 stub"; no remote execution
path exists anywhere; cloud shorthands fabricate hostnames without calling
providers; SSH private keys stored plaintext (`ssh_key.rs:29-39`). Any fleet
feature built on today's `server` table would ship broken. Disposition:
REFACTOR-then-EXTEND (§14) — and document the limitation now (§25).
**[FACT]**

**W10. Schema ownership split (chatops) + constraint gaps.** Chatops tables
created outside migrations (`sqlite_store.rs:24-33`) — restore/backup and
fresh-install drift; JSON columns without `json_valid` CHECKs;
`update_history` timestamps TEXT-RFC3339 vs INTEGER-unix elsewhere.
Disposition: HARDEN (§17). **[FACT]**

## 8. Unified orchestration architecture

Design constraints honored: no second database, no external queue, no K8s;
SQLite + tokio only; hexagonal (engine core in `sovereign-core`, persistence
in the storage adapter); single-host-first; multi-server later via the *same*
engine. All new abstractions below are **[RECOMMENDATION]**; the seeds they
generalize (0024 lease CAS columns, 0027 generation checkpoint, backoff
loops) are **[FACT]**.

### 8.1 Model

```
job_defn (versioned workflow definition, optional — most jobs are 1 step)
   id, kind (e.g. "deploy", "cert.issue", "poll.repo"), version, spec_json

job  (durable unit of at-least-once execution)
   id, kind, target_scope (resource key for serialization, e.g. app:<id>),
   idempotency_key UNIQUE, state, attempt, max_attempts, not_before (retry
   backoff / schedule), deadline, lease_owner, lease_expires_at,
   fencing_token (bump per acquire), checkpoint_json (durable progress per
   step), result/error_class, audit_correlation_id, created_by, ts cols

event_inbox  (dedupe of inbound triggers)
   source, external_id UNIQUE (delivery id / commit sha), payload_hash,
   seen_at  → INSERT OR IGNORE is the dedupe

event_outbox (durable side-effect intents, esp. notifications/webhooks)
   id, topic, payload_json (redacted), state, attempts, next_try_at
```

Execution semantics: **at-least-once + idempotent effects + checkpointed
progress**, never "exactly-once" claims for external calls. The reconciler
pattern from `use_cases/reconcile.rs` is the template: *record intent
durably → execute via adapter → observe actual state → credit only on
verified observation* — generalized.

### 8.2 Engine loop (single daemon worker pool)

- Poll/claim in ONE short transaction (no network under lock):
  `UPDATE job SET lease_owner=?, lease_expires_at=now+L,
  fencing_token=fencing_token+1 WHERE state='queued' AND
  (not_before IS NULL OR not_before<=now) AND (lease_expires_at IS NULL OR
  lease_expires_at<now) AND target_scope NOT IN (holding write tx)` —
  RETURNING id/fencing_token. SQLite has no SKIP LOCKED, but a single-writer
  claim `UPDATE…RETURNING` is equivalent for our fan-out (one claim per row
  because the CAS bumps state). **[FACT: sqlx supports RETURNING on SQLite 3.35+;
  https://www.sqlite.org/lang_returning.html]**
- `tokio::spawn` bounded by `JoinSet` semaphore (config max concurrent,
  default small e.g. 4) and per-`target_scope` serialization (jobs with the
  same scope never run concurrently — prevents deploy×rollback races on one
  app).
- Every handler receives `JobContext{job_id, fencing_token, cancel_token,
  checkpoint}`; persisting progress = `UPDATE job SET checkpoint_json=?
  WHERE id=? AND fencing_token=?` — a stale (evicted) worker's writes fail
  closed = **worker fencing without a coordinator**. **[RECOMMENDATION]**
- Failure taxonomy recorded on the job row: `retryable` (backoff
  `min(max_backoff, base*2^attempt)` + jitter), `permanent` (fail +
  notify), `ambiguous` (external call outcome unknown → move to
  `needs-inspection`, run adapter's `inspect()`; only reconciliation, never
  blind retry), `compensatable` (run declared compensation if safe, else
  escalate), `needs-operator` (park; explicit CLI resume).
- Sweeper on daemon start + periodic: requeue expired leases (attempt+1),
  close past-deadline as `timed_out` (never assume effect didn't happen —
  route through inspect), materialize missing schedules (see 8.4).
- Cancellation: shared `CancellationToken` (already the daemon pattern) +
  per-job token from an in-DB `cancel_requested` flag checked at step
  boundaries; external ops in flight when cancel hits are *inspected*, not
  reissued. **[RECOMMENDATION]**

### 8.3 Trigger classes (all converge on the same lifecycle)

| Class | Examples | Behavior |
|---|---|---|
| sync request | CLI CRUD, `route apply` dry-run | stay synchronous; no job row |
| durable async | deploy, cert issue, backup, self-update, restore | job row created **before** responding to caller; CLI gains `job status/wait/cancel` |
| periodic | reconciler tick, prober, retention, poll | schedule spec → next-fire job materialized after each run (durable across restart) |
| inbound event | webhook, chatops command | inbox dedupe → job(s) via automation rules |
| human-approved | destructive restores, fleet drains | job parked in `awaiting_approval`; approve = RBAC-gated transition |

No webhook/automation/scheduler may call use-case internals directly; they
enqueue jobs that call the same authorized use cases (mission §6F rule).
Deployments: keep the existing 0024 lease columns as the *in-flight
serialization* for the deploy step itself; the job row wraps it (migration
18 adds `job` tables, does not touch 0024 semantics). **[RECOMMENDATION]**

### 8.4 Scheduling without a cron dependency

`schedule` table: `id, kind, spec_json, cron_text, params, enabled,
last_run_at, next_run_at (INTEGER unix), catchup_policy (skip|once)`. On
daemon start and each engine tick: for each enabled schedule with
`next_run_at <= now`, enqueue job with idempotency_key
`schedule:<id>:<slot>` (slot = stored next_run_at ⇒ restart-safe, duplicate-
safe), then advance next_run_at. Missed-while-down = one run (catchup once)
or zero (skip), per policy — never an unbounded catch-up storm.
`next_run_at` computation needs a small cron parser; recommend `cron`
crate (https://crates.io/crates/cron) or hand-rolled subset (minute/hour/
day patterns only) — decision left open (§24 U4). **[RECOMMENDATION]**

### 8.5 State distinctness (mission §4 rule)

`job.state` (execution) ≠ domain status (`Deployment.status`, business
outcome) ≠ desired state (`proxy_route_state.desired`) ≠ observed actual
(`ProxySnapshot`). A successful `deploy` job means the FSM reached
`Healthy`; a failed job with the app still serving the OLD deployment is a
legitimate terminal state (compensation already the norm in
bluegreen/auto-rollback). **[RECOMMENDATION, consistent with FACT of current FSM]**

## 9. State machines and failure semantics

### 9.1 Existing FSMs (all enforced at the storage choke point) **[FACT]**

- Deployment: `Pending→Building→Pushing→Starting→Healthy|Failed`,
  `Healthy→RolledBack` (auto-rollback), any-active→Failed; proptests pin
  the relation (commit fd06e66).
- Certificate: `Requested→Issuing→Active→RenewalDue→Active`, `→Failed`;
  renewal sweep in `use_cases/reconcile.rs::sweep_certificate_renewals`
  moves `Active→RenewalDue` inside the 20-day window.
- Secret status: `Active→Retired` intended one-way; **storage `set_status`
  does not enforce** (`secret.rs:176-214`) — a P0 fix, and rollback must
  never reactivate (`Retired→Active` forbidden; mission §9 rule).
- App: `Active→Draining→Archived`. Server: `Registered→…→Unreachable`
  FSM **exists in domain but unwired** (no heartbeat sweeper).
- Route/cert generation: monotonic `generation` vs `applied_generation`
  (0027) — not an FSM but an invariant: `applied ≤ desired`, credit only
  after verified serving.

### 9.2 Job FSM (new) **[RECOMMENDATION]**

```
 queued → running → succeeded
   ↑  ↑       │ → failed_permanent
   │  │       │ → failed_retryable → (backoff) → queued
   │  │       │ → ambiguous → inspecting → succeeded|failed_retryable|needs_operator
   │  └────────┘ → cancelled (requested at step boundary; in-flight effects → inspecting)
 awaiting_approval → queued | cancelled
 needs_operator → queued (operator resume) | closed
 timed_out (deadline; effect status unknown → inspecting path)
```

Legality enforced exactly like other FSMs: transition table in
`sovereign-core::domain`, CAS on `(id, fencing_token, state)` in storage.

### 9.3 Crash-point semantics (mission §5 checklist) **[RECOMMENDATION]**

| Crash point | Recovery |
|---|---|
| before job persistence | nothing happened; caller never got a job id (request failed) — safe, at-most-once for *submission* by design |
| after persist, before execute | sweeper/reconcile-on-start leaves row `queued`; runs later |
| after external success, before recording | state=`running`, lease live → re-acquire after expiry → **inspect** adapter state (container exists? generation applied? cert issued?) and credit; this is why every adapter needs an observe method (routes/certs already have `inspect`/`load_route_state` **[FACT]**; runtime needs `describe_container` — small port addition) |
| duplicate submission | idempotency_key UNIQUE → INSERT OR IGNORE returns existing job |
| duplicate/out-of-order webhook | inbox dedupe + `last_observed_commit` compare: older sha than deployed ⇒ record + skip action unless force-ref |
| worker pause > lease | fencing token bumps; stale worker's writes CAS-fail → self-terminate |
| two workers same op | per-scope serialization + lease CAS |
| concurrent operator edits | domain `version` CAS (already **[FACT]**) |
| remote API success, response lost | ambiguous ⇒ inspect, never blind-reissue (esp. create-instance: provider-side name/tag lookup first) |
| SQLite BUSY | bounded retry wrapper w/ backoff at engine (not during open write tx) — currently absent **[FACT]** |
| SQLite disk-full | job fails `retryable`; engine pauses claiming new jobs after N consecutive storage errors; daemon `/health` readiness flips false (§19); doctor check for FS headroom |
| bad/expired creds | `needs_operator` + one notification; never hot-loop |
| daemon shutdown mid-job | cancellation → in-flight step marked ambiguous; lease expires naturally on restart ⇒ inspect path; graceful: cancel token + bounded drain before exit (pattern already in `daemon.rs` run() **[FACT]**) |
| manual external change | reconcilers are the answer (routes **[FACT]**; add container-drift + cert-drift reconcilers as jobs) |

**Post-crash invariants**: (I1) no job without durable row; (I2) applied
route generation ≤ verified serving; (I3) at most one running job per
target_scope; (I4) audit event exists for every state transition that
crossed a trust boundary; (I5) secrets plaintext lifetime ≤ process memory
of the delivering daemon (today violated by W1). **[RECOMMENDATION + FACT]**

---

## 10. Deployment and build architecture

### 10.1 Verified current state **[FACT]**

- Sources today: Docker image ref (digest-pinned pull path in
  `runtime-docker`), pre-built `.sov` archive (native path), `build`/`pack`
  strategy recorded-but-Failed (honest stubs in the deploy use case).
- `app.yaml`: `deny_unknown_fields` serde validation + proptests.
- Lifecycle: FSM §9.1; secrets injected per §13; ephemeral host port
  allocated by Docker; single health probe; prober afterwards (Docker-only).
- Rollback: manual (deployment rows retain history) + auto (prober →
  `trigger_auto_rollback`, audit `reason=health_failure`).
- Isolation: none (§7 W7).

### 10.2 Target design (all EXTEND, no replacement) **[RECOMMENDATION]**

**Deployment as a job.** `deploy` becomes a durable job (kind `deploy`,
scope `app:<id>`) running steps: preflight → secrets-resolve →
runtime-start → health-gate → route-switch → credit. CLI/API/ChatOps/webhook
all enqueue the same job; the existing 0024 lease columns remain the
inner-transaction guard. `sovereign deploy` gains `--wait` (default, prints
progress from job checkpoints) vs `--no-wait` (returns job id; JSON envelope
already supports this shape via `output::Envelope`).

**Sources.** Keep Docker + `.sov`. Add *git source* metadata table
(`app_source`: app_id, url, ref, subpath, last_observed_commit, auth
secret-ref-id — **credential id, never the key/token** (invariant 8)). Git
checkout+build runs **only as a sandboxed build job** (§10.3), never by the
daemon process calling `git` on attacker-controlled URLs without an
allowlist (today `sovereign-git/normalize_url` accepts arbitrary
http/git@ — SSRF-adjacent; wire provider allowlist + deny link-local
169.254.0.0/16 + metadata IPs before enabling).

**Build pipeline (staging).** P1: manual "bring-your-own-artifact" only
(current `.sov` upload path, hardened: signature option §15, size limits +
decompression-ratio caps + hardlink rejection in `sovereign-pack/archive.rs`
— currently absent **[FACT]**). P2: builder job kind running in a
resource-capped container (uses W7's fixed limits), producing digest-named
artifacts under `/var/lib/sovereign/artifacts/` with `checksums.sha256`
plus optional cosign signing (key or keyless-local for air-gap).
Reproducible-build and SBOM goals: DEFER (CI already emits SBOM for the
platform itself — `release.yml` cyclonedx step **[FACT]**).

**Health semantics.** Split startup probe (N successive OKs within
deadline — use `DEFAULT_HEALTH_TIMEOUT` today ignored) vs readiness (route
eligibility) vs continuous liveness (prober). Extend `ProberSupervisor`
reconcile to cover **native deployments** too (healthcheck via HTTP GET on
unit's port — RuntimePort addition `describe_service`), closing the W8 gap
where native apps have no prober **[FACT gap]**.

**Strategies.** Recreate + bluegreen stay (both real in code); README's
"rolling" stays **out** until a second upstream per route is supported by
both proxy engines — typed route model would need weighted targets
(`ports/proxy.rs`) — classify DEFER with doc fix now (§3.1 conflict).
Promotion gates (dev→prod env): P2, via approvals on jobs (§8.3) rather
than new machinery.

**Resource limits (P0-adjacent, unblocks multi-tenant).** Docker: set
`memory`, `nano_cpus`, `pids_limit`, read-only rootfs option,
`no-new-privileges`, per-app network (`sovereign-net`) with the proxy on a
bridge that can reach app ports; explicit `ports` allowlist from app.yaml.
Native unit: append `MemoryMax=`, `CPUQuota=`, `TasksMax=`,
`DynamicUser=` where compatible with FTP-jail sharing. Evidence: bollard
`HostConfig`/`Resources` fields
(https://docs.docker.com/reference/api/engine/version/v1.47/#tag/Container/operation/ContainerCreate).
Acceptance: negative test — app at limit gets OOM-killed, recorded as
`Failed` with reason, sibling app unaffected.

## 11. Git polling, webhooks and automations

### 11.1 Verified today **[FACT]**

- Inbound webhook: HMAC-SHA256 constant-time verify, fail-closed
  (`sovereign-git/webhook.rs:127-141,302-418`); tested. **No** replay/delivery-ID
  dedupe cache; **no** size cap found; handler is not wired into the binary
  (`sovereign-git` unused, A9).
- Polling: none. Automations: none. Outbound webhooks: none.

### 11.2 Target **[RECOMMENDATION]** (all rides on §8 engine)

- **Poller job** (kind `poll.repo`, scope `source:<id>`, periodic per
  `schedule` with jitter): `git ls-remote` (or provider API when token
  present) against allowlisted hosts; compare `last_observed_commit`;
  change ⇒ enqueue deploy job with idempotency_key
  `deploy:<source_id>:<commit>` (dedupes webhook↔poll automatically —
  mission §6C requirement falls out of the key design). Force-push/deleted
  ref: only refs pinned in `app_source.ref` matter; record observed value
  regardless (audit trail of repo history).
- **Webhook ingest**: keep verify; add (a) request-size limit (cap e.g.
  1 MiB before parse), (b) `event_inbox` INSERT OR IGNORE on
  `delivery_id` header (GitHub) / `X-Gitlab-Delivery-UUID` etc., (c) map to
  the same idempotency key as poller, (d) durable payload copy **redacted**
  (strip secrets-looking fields; store hash + minimal fields). Unknown repo
  ⇒ 202 + audit "unbound webhook", never auto-create.
- **Outbound webhooks** (P2): event_outbox rows fed by domain events
  (deployment succeeded/failed, cert renewed); HMAC-signed delivery
  (shared-secret per destination), retry with backoff from outbox state,
  dead-letter after N, SSRF guard reusing `ensure_upstream_port_allowed`
  idea extended to URL scheme/host policy (no link-local, no
  `169.254.169.254` cloud metadata — cite cloud-provider guidance, e.g.
  https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instancedata-data-protection.html).
- **Automations** (P2): small rule table (trigger kind, filter json,
  action kind, cooldown_secs, max_inflight, enabled). Action ⊆ {deploy,
  run-job-kind, notify} — deliberately NOT arbitrary scripts (that's an
  RCE surface without a sandbox story). Loop prevention = cooldown +
  per-scope serialization + `created_by` lineage on job (a job created by
  automation X cannot re-trigger rule X within its cooldown).
- **Secret rotation trigger** (P1): `secret rotate` job = update storage +
  enqueue redeploy/rollout for dependent apps (the "staged rotation" of
  mission §9) — depends only on job engine + existing deploy path.

## 12. Traffic, hosting and certificate operations

### 12.1 Verified baseline (working tree, §2.4) **[FACT]**

The P0/P1 program already delivers: canonical typed routes; two engines
behind one `ProxyPort` contract (Caddy admin-API diff vs nginx
render-test-publish-reload); candidate validation before activation;
`ensure_upstream_port_allowed` denylist; route generations with
inspect-verified credit (0027 + `use_cases/reconcile.rs`); certificate
inventory FSM + renewal sweep (0026); per-app default hostnames
(`V0_DEFAULT_HOST_SUFFIX`, `.sovereign.local`); single-writer reconciler
loop with backoff, daemon-wired.

### 12.2 Remaining work **[RECOMMENDATION]**

- **Domain ownership verification** (P1): ACME issuance is the de-facto
  ownership proof for HTTP-01/DNS-01; for Caddy-native mode document the
  gap. `domain` gains `verified_at` + challenge FK; routes for unverified
  non-platform hostnames refuse to reconcile (defense: tenant A claims
  tenant B's domain). **[UNRESOLVED U5: does DNS-01 pre-verification via LE
  staging test-cert suffice? spike needed]**
- **Cert mode arbitration** (P1): one owner per hostname — engine rule: if
  a Sovereign-managed cert row is Active for the hostname set, reconciler
  pushes it to the engine (Caddy `tls cert/key` directives; nginx
  `ssl_certificate`); else Caddy-native `tls internal`/ACME stays. Enforce
  via the 0026 partial-unique index (already **[FACT]**) — plan only adds
  the reconciler branch (`cert issue/renew` job kinds riding outbox of
  renewal-sweep detections).
- **`sovereign-le` graduation** (P1): today shells certbot
  (`certbot.rs` 820 L) + `dns.rs`/`webroot.rs`. Either (a) keep certbot
  dependency (simpler, violates "minimal external infra" mildly) or
  (**U6: decide**) (b) move to `rustls-acme`/`instant-acme` in-process.
  Recommend (a) for now — working code, focus budget on P0s — and record
  (b) as V1. HTTP-01 propagation waits + cleanup already partly in
  `webroot.rs`/`timer.rs` **[FACT: files exist; behavior [I] beyond unit]**.
- **DNS provider adapters** (P2, DNS-01 only): least-privilege tokens
  stored as *secrets* (age envelope), referenced by id from `dns_cred` —
  never inline (invariant 8; today none exist, so no violation).
- **Expiry alerts** (P1): renewal-sweep already flags `RenewalDue`; wire a
  notify outbox event (30/14/3 days) — cheap on §8.
- **Per-app timeouts/limits in routes** (P2): extend `DesiredRoute` with
  optional `request_timeout`, `max_conns`; both engines map natively
  (Caddy `transport http read_timeout`; nginx `proxy_read_timeout`,
  `limit_conn`). Route generation bump semantics unchanged (content change
  ⇒ new generation **[FACT of 0027 contract]**).
- **Traffic-switch verification**: post-apply check currently
  config-surface (`inspect()`); add optional live-probe (HTTPS dial of new
  route w/ Host header) for cert-swaps before crediting `Active` (P2 —
  trade-off: probe can flap on DNS lag; keep credit on config-verified,
  alert on probe-failed). **[RECOMMENDATION]**
- **phpMyAdmin / FTP hosting** (P2, currently DNI — mission §7H): design as
  provisioning job kinds against the same route model (pma = a built-in
  app instance with per-DB-user env from secrets manager; FTP =
  `systemd`-managed vsftpd with per-app jail units). Credentials: one-time
  display, expiring token rows (join-token pattern from 0019 reused),
  revocation = revoke token + drain job. Explicitly out until fleet auth
 (W9) and P0s land; **do not start these features on the current authz
  model**. **[RECOMMENDATION]**

---

## 13. Identity, authorization and secrets

### 13.1 Verified auth core **[FACT]**

Good parts (PRESERVE): argon2id m=64 MiB t=3 p=1; dummy-verify on unknown
user to equalize timing (`daemon.rs:461,62`); tokens = SHA-256 of 32-byte
OsRng base64url, DB-hash-only, expiry enforced at auth (`daemon.rs:231-236`);
OIDC state single-use, pending cap 128 / TTL 600 s; login throttle 10/hr/IP
(in-memory); extensive rbac/oidc/proptest coverage of the *model*.

Broken parts (all **[FACT]**):
- B1 middleware ignores scopes/roles → any valid token = full operator
  (`/agent/servers`, `/dashboard`, `/metrics`).
- B2 `rbac::from_str_loose` maps any unknown actor string → `Operator`
  (Owner bypass) — deny-by-default inversion.
- B3 login mints scope `"api"` — not a valid `Action`.
- B4 disable-user does not revoke tokens; middleware never re-checks user
  enabled; password login doesn't check either (only OIDC path,
  `daemon_oidc.rs:584-625`).
- B5 `app.owner` tenancy never enforced anywhere.
- B6 CLI `commands_user/commands_token` discard the token (`let _ = _token;`).
- B7 OIDC accepts token→userinfo over TLS with **no** JWT `iss/aud/nonce/
  signature` validation; PKCE Google-only.
- B8 throttle in-memory: lost on restart; no lockout.
- B9 bootstrap_state inert at auth time.

### 13.2 Target authorization program (P0) **[RECOMMENDATION]**

One gate function, every surface (CLI dispatch, HTTP middleware, chatops,
job handlers, agent endpoints):
`authorize(actor, credential_kind, action, resource_scope) -> Result<Audit, Deny>`.

Steps, each independently shippable with tests:
1. Fix the model bugs: `from_str_loose` → deny (unknown actor = `System`
   only where constructed internally); login scope `"api"` → real Action
   set; delete Owner-bypass default.
2. Middleware: resolve token → user row → **enabled check** + expiry +
   scopes; attach `Actor` to request parts; route table declares required
   Action; agent routes require agent-cert kind, never operator tokens.
3. Revocation semantics: disable/archive ⇒ revoke all tokens (UPDATE
   api_token SET revoked), delete secret material? no — tokens only;
   enforce-at-request even if cleanup lags (mission §8 rule).
4. Tenancy: `resource_scope` = (owner principal, app id…); enforce in use
   cases taking `AppId` (single choke like the FSM one); admin actions
   (create-any, list-all) gated by role. Negative-test matrix: 2 owners ×
   every mutating route ⇒ expect 403 cross-tenant (currently all would
   200 **[FACT]**).
5. Last-owner protection: refuse role-demotion/disable of the final active
   Owner (CAS-guarded count query) + race-resistant bootstrap when `user`
   table empty (single-use bootstrap token file 0600, consumed in one txn).
6. CLI parity: dispatch passes token/actor into use cases (fixes B6).
7. OIDC hardening: validate ID-token JWT (signature via JWKS, `iss`,
   `aud`, `nonce`, `exp`) — RFC 6749/7519/OIDC Core
   (https://openid.net/specs/openid-connect-core-1_0.html#IDTokenValidation);
   PKCE both providers; state→ durable nonce to survive restart (outbox-
   style row, P1 polish).
8. Throttle→ durable counters table (rides §8 migrations) + account
   lockout w/ admin unlock (audit-logged).

### 13.3 Secrets lifecycle **[FACT base + RECOMMENDATION]**

Envelope PRESERVE (no format migration evidence-backed need): master key
`/var/lib/sovereign/master.key` 0600 (unix only — **Windows: no ACL set**;
document as unsupported or implement ACL, U7), `AGE-SOVEREIGN-WRAPPED-V1`,
Argon2id params bounded-validated (`wrapped.rs:150-160`), per-secret X25519
recipients, partial-unique live constraint (0005:50).

P0 fixes:
- S1 **native delivery leak (W1)**: replace `Environment=K=V` with
  `EnvironmentFile=/var/lib/sovereign/creds/<app>.env` written 0600
  (root:root) at deploy, deleted on undrain/rollback failure paths — or
  (preferred, trade-off: needs systemd ≥251 & app reads
  `$CREDENTIALS_DIRECTORY`) `LoadCredentialEncrypted=`
  (https://systemd.io/CREDENTIALS/). Decide per minimum-supported-distro
  (Ubuntu 22.04=249, Debian 12=252, Alpine varies) → [UNRESOLVED U8:
  EnvironmentFile-with-0600 for all, LoadCredential for ≥252 opt-in —
  recommended default]. Zeroize the plaintext `Vec` (drop of
  `secrets::SecretString`), fix the lying doc (`commands_secret.rs:145-148`).
  Negative test: after native deploy, `grep -r SECRET /etc/systemd` finds
  nothing; unit file mode 0644 contains no secret bytes.
- S2 enforce secret status FSM in `secret.rs:176-214` (Retired is terminal;
  rollback never reactivates — mission §9); audit on every transition.
- S3 authorization-before-decrypt: decrypt path must run through §13.2
  gate with the app's tenant scope (today whoever has operator token).
- S4 plaintext surface audit: redact notify-channel credentials
  (`config_json` bot_token/api_key/routing_key → store as secrets, log
  scrubbers; mission §13) and SSH private keys (`ssh_key.rs:29-39` →
  age-envelope or drop the feature until fleet needs them — ties into W9).
- S5 master key in backups: include *wrapped* master key (already
  passphrase-wrapped) + document recovery procedure; refuse backup without
  key material present (today: silent undecryptable snapshots **[FACT]**).

## 14. Server fleet and cloud-provider operations

Verified **[FACT]**: server CRUD + per-server labels; join tokens (0019)
issuance; agent key fingerprint header auth scaffold; enroll endpoint
returns "V1.0 stub"; **zero** remote-execution code; `server` FSM
Unreachable transition unwired (no heartbeat consumer); cloud: Hetzner real
(token zeroized), AWS/Azure/GCP/DO/Oracle/Linode = stubs; shorthands
fabricate example hostnames.

Program **[RECOMMENDATION]**:
- F0 (document): README/llms.txt must state fleet=registry-only today
  (fixes §3.1 false-flag in the other direction too).
- F1 (P1) agent channel v1: enrollment = durable job; agent gets a
  per-server **agent certificate/token** (kind `agent`, not operator —
  middleware gate §13.2 distinguishes kinds); heartbeat writes
  `server.last_seen_at` (unix secs); sweeper job flips Unreachable (wires
  the dead FSM); version handshake (proto crate DTO) refuses mixed major.
- F2 (P1) remote jobs: job kind `remote.exec` — control plane enqueues,
  agent **polls work** (`/agent/jobs/claim` = the §8.2 claim transaction
  scoped `server:<id>`) rather than SSH from daemon (preserves firewall
  reality, kills the plaintext-key need). Results reported via
  checkpoint/complete with fencing token; ambiguous timeouts → inspect via
  agent-reported state, never blind resend (mission §10 rule).
  Per-server serialization + bounded fleet concurrency (engine config).
- F3 (P2) rolling fleet ops (deploy-per-server batches, partial-success
  report, drain/decommission jobs). Decommission = revoke agent cred +
  drain routes (reconciler drops its DesiredRoutes) + delete keys.
- F4 cloud (P2): keep Hetzner only until F1-F2 real; finish providers as
  thin API adapters behind a `CloudPort` created-instance job that
  *inspects* provider state by tag/name before retrying (idempotent
  create); orphan sweep job lists-by-tag and reports (never auto-deletes
  without approval class). Respect provider rate limits via per-provider
  token bucket in outbox-style queue.
- Non-negotiable: hosted workloads (tenant apps/tokens) never receive
  agent-kind credentials; agent endpoints accept agent-kind only. **[FACT:
  today register_server auto-assigns Agent role — fix in same slice].**

## 15. Backup, recovery and updates

Verified **[FACT]**: `VACUUM INTO` snapshot → `FileBackupSink`;
`verify` (sqlite integrity_check) real; prune broken (W4); restore =
write-to-alternate-path only (no cutover tooling); master key not backed
up; RBAC BackupCreate gates ops; self-update = manifest fetch, SHA-256
vs same-manifest field (W3), binary swap + doctor-after-update +
auto-rollback-to-previous-binary; `mark_update_rolled_back` double-called;
no backup-before-migrate; orphan `update_history`/`.tmp` uncleaned.

Program **[RECOMMENDATION]**:
- B1 fix prune semantics: retention job may not DELETE audit rows the
  append-only trigger protects. Choose: (a) `audit_archive` table +
  attest-and-move (single txn: insert to archive w/ rolling
  `MERKLE`-free hash chain? keep simple: per-archive checksum row, then
  delete inside a `PRAGMA defer_foreign_keys`-style privileged txn gated
  by a one-time `retention_epoch` table the trigger honors), or (b) keep
  audit forever, prune only *other* tables + backup files. Recommend (b)
  first (honest to "audit evidence" principle, RPO/RTO unaffected), (a)
  only with a signed manifest of what was archived. Ship a failing-then-
  passing test either way (current prune bug has no test **[FACT]**).
- B2 backup set = snapshot + `master.key.wrapped` + artifacts index +
  `certificates` private keys (already in DB ciphertext? cert PEM storage
  location needs verification — [UNRESOLVED U9]) + proxy/caddy state
  directory list. `backup create` refuses if master key missing/unreadable.
- B3 `backup restore` as an approval-class job with preflight: verify →
  version-compat check (binary ≥ migration max seen) → stop workers →
  swap file (old kept as `.pre-restore`) → migrate-forward-if-needed →
  doctor full → reconcile → readiness gate before re-enabling traffic.
  Clean-host runbook: key recovery first (unwrap master key), then restore,
  then enroll. Stale-security guard: restore **re-checks** revoked token
  list? No — accepting a snapshot resurrects revocations; mitigation =
  revocation also written to append-only audit + a `security_epoch`
  singleton incremented on revoke/disable; restore refuses epoch <
  running-daemon-known epoch (mission §11 anti-resurrection rule). Simple
  and durable: keep epoch file outside DB too (`/var/lib/sovereign/
  security_epoch`, 0600) — [UNRESOLVED U10: file vs DB authoritative].
- B4 update trust (W3): verify cosign signature against pinned
  `--identity reg:github.com/<org>/<repo> --cert-oidc-issuer
  https://token.actions.githubusercontent.com` (matches release.yml's
  keyless workflow), keep SHA as secondary; embed verifier in binary
  (no network-of-trust install needed); air-gap: support offline
  `cosign verify --offline` style via bundled public key mode (U11: choose
  identity-pin vs embedded pub-key default; recommend identity-pin w/
  embedded fallback list).
- B5 interrupted-update reconciliation: on boot, scan `update_history` for
  `in_progress` + `.tmp` binaries; resume-or-abort deterministically;
  doctor check for residue. Add backup-before-migrate hook (B2 snapshot)
  before any schema-changing update (mission §12 coordination rule);
  binary rollback ≠ schema rollback — document + `security_epoch`-style
  `schema_version` refuse-downgrade guard.

## 16. Security threat model (per-adversary digest)

Format: surface → preconditions → path → mitigations today → residual →
severity → fix-ref. Critical entries only (full matrix = work item T6 §20).

1. **Local-user secret theft** (high, **[FACT]**): any account reading
   `/etc/systemd/system/*.service` ⇒ all tenants' env secrets (W1). Fix §13.3 S1.
2. **Cross-tenant takeover** (high): any authenticated principal can
   mutate any app/domain/secret via API/CLI (B1/B5) — malicious-tenant
   model defeated entirely today. Fix §13.2.
3. **Supply-chain root compromise** (high): manifest-endpoint MITM/
   takeover ⇒ unsigned update ⇒ root RCE (W3). Fix §15 B4.
4. **Forged/replayed webhook** (med): HMAC fail-closed (good **[FACT]**),
   but no delivery dedupe ⇒ repeated deploys within reason; replayable
   until secret rotation. Fix §11.2 inbox.
5. **Malicious .sov** (med): traversal/symlink blocked (**[FACT]**
   `archive.rs:113-121`), hardlinks + unbounded decompression NOT
   (disk-fill/extraction escape via hardlink to /etc? tar hardlinks can't
   write through target… but can *create* links to existing files →
   later path confusion; cap entries + reject non-regular) and no
   signature. Fix §10.2 packaging hardening + fuzz extract path.
6. **Container escape / lateral** (med-high): shared bridge + no limits
   (W7); one tenant app reaches others' ports & resources. Fix §10.2
   limits/network.
7. **SSRF via routes/git** (med): platform-port denylist exists (**[FACT]**);
   gaps: git URLs arbitrary hosts (incl. metadata IP), outbound webhooks
   none yet; add URL host policy with the same denylist idea. Fix §10.2/§11.2.
8. **Token theft** (med): hashes stored safely (**[FACT]**); theft → full
   operator (B1) and survives disable (B4). Fix §13.2.
9. **OIDC identity spoofing/replay** (med): no JWT validation (B7) —
   attacker-controlled IdP response trusted field-wise. Fix §13.2.7.
10. **Backup tamper/restore-stale** (med): no integrity chain; revocations
    resurrect (B3 gap). Fix §15 B3, checksummed manifest, epoch guard.
11. **Resource exhaustion** (med): unbounded tables (W4), no disk
    preflight, `VACUUM INTO` string-interpolated path (verify quoting —
    **[FACT]** interpolation exists, injection is path-shape not SQLi
    since `PRAGMA`/attach contexts differ; needs U12 spike). Fix §17
    retention + doctor FS checks.
12. **Privileged-host attacker**: out of scope by design — document
    (zeroize/env-file still helps non-root local users; nothing resists
    root). Mission §15 honesty rule: say so in README. **[RECOMMENDATION]**

Compliance honesty: no certification claims from triggers/tests (mission
rule); `vex/` + security-audit.yml are advisory inputs only **[FACT:
workflows exist; enforcement level [I]]**.

---

## 17. SQLite invariants and migration plan

### 17.1 Invariants to preserve **[FACT unless noted]**

- Forward-only `sqlx::migrate!`; numbering gaps are permanent (0006,
  0010–0013 never existed) — never renumber.
- Append-only `audit_event` via `RAISE(ABORT)` triggers (tested).
- Optimistic `version` CAS on domain rows; singleton-table pattern
  `CHECK (id = 1)` (settings, 0027 route state).
- Partial unique indexes for "one live row per key" (0005:50 secret; 0026
  cert hostname-set).
- BLOB uuid PKs; INTEGER unix-seconds timestamps (exception:
  `update_history` TEXT RFC3339 — normalize going forward, do not churn
  old rows).
- FKs ON per-connection (pool setup), which is exactly what makes the
  0008/0015 in-migration `PRAGMA foreign_keys` statements no-ops
  (https://www.sqlite.org/pragma.html#pragma_foreign_keys — "setting is a
  no-op inside a transaction").

### 17.2 Migration program (each = one forward migration; none run here)**[RECOMMENDATION]**

| # | Migration | Content | Hazard controls |
|---|---|---|---|
| M1 | 0028_orchestrator | `job` (+lease/fencing cols), `schedule`, `event_inbox`, `event_outbox` per §8.1 | additive only; `idempotency_key` UNIQUE + `INSERT OR IGNORE` backfill-safe |
| M2 | 0029_authz | `token_epoch`/`security_epoch` singleton; index `api_token(user_id, revoked)`; user `enabled` enforcement needs no schema (verify column exists first) | backfill epoch=1; UPDATE…FROM empty table safe |
| M3 | 0030_git_source | `app_source` (url, ref, subpath, last_observed_commit, cred_ref→secret id FK) | FK to secret: on-delete RESTRICT (no orphan creds) |
| M4 | 0031_retention | retention policy rows for `app_metric`, `notifier_event`, `join_token`, `certificate_operations` (NOT audit — see B1) + `retention_run` marker | DELETE loops in bounded tx (avoid long write tx) |
| M5 | 0032_chatops_in_migrations | recreate the `CREATE IF NOT EXISTS` chatops tables via tracked migration **only if** they diverge from `sqlite_store.rs` (diff first); otherwise fold existing DDL in and mark deprecated path | duplicate-detect via `IF NOT EXISTS` semantics; U13 spike on actual schema drift |
| M6 | 0034_fleet | `server.last_seen_at`, agent credential kind column w/ backfill `role` fix (register_server always-Agent bug) | defaults + audit before role change |
| M7 | json_valid CHECKs | new tables get `CHECK(json_valid(...))`; old JSON columns: guard **only in new shadow-and-swap migrations** *if* a genuine need appears — otherwise document as accepted debt (12-factor honesty; churn risk > benefit) | never rebuild `app` (0008 precedent = the warning) |

**0008/0015 lesson → standing rule**: destructive table rebuilds are
banned in new migrations unless preceded by a data-shape preflight query
in the migration itself (`SELECT count(*) … fk-violators → INSERT INTO
_migration_abort` trick via CHECK/RAISE) — plus a CI upgrade-drill matrix
(§20 T-12) that snapshots populated DBs at 0014/0020/0027 HEADs and
migrates them forward on every release PR.

**Write-transaction discipline** (mission §16): all engine claims/checkpoints
are single-statement tx; no network/build/probe inside any tx; BUSY retry
wrapper (bounded, jittered) added in storage adapter layer once — benefits
every caller. **[RECOMMENDATION]**

## 18. API, CLI and operational contracts

**[FACT base]**: `cli.rs` 1168 L enum dispatch; `output::Envelope` JSON
already stable-shaped; `AppExit` codes; daemon = 8 route groups;
`sovereign-proto` DTOs + llms.txt current; chatops commands reuse core use
cases (good precedent).

Program **[RECOMMENDATION]**:

1. **Job verbs** (new): `sovereign job list|status|wait|cancel|resume|approve
   [--json]`; HTTP `/api/jobs…` with the same authorize() gate. `deploy/
   backup/update/cert` gain `--no-wait` returning `{job_id}`. Envelope
   versioning: add `schema_version` int to Envelope (breaking-free).
2. **Exit-code stability table** documented in llms.txt + man page
   (`clap_mangen` already a workspace dep **[FACT]**).
3. **CLI↔API parity test harness**: for each mutating command, table-driven
   test asserting same use-case function + same audit event shape from CLI
   and HTTP paths (extends existing proto tests). Closes A6/B6 class of
   drift permanently.
4. **Auth tiers in routes table**: `public | tenant | operator | agent |
   approval-required` declared once, consumed by middleware + OpenAPI +
   llms.txt generator (fixes §3.2 stale REST catalog via drift test: CI
   job diffs compiled route set vs docs — precedent: llms.txt already
   drift-tested).
5. **Agent surface**: `/agent/*` accepts agent-kind only (§14 F1);
   documented: agent doc access ≠ authority (mission §18 rule).
6. **Progress events**: `job wait` streams NDJSON progress (checkpoint
   deltas) — single format reused by TUI panes and web UI (both are thin
   readers **[FACT]**, so they adopt it nearly free).
7. Preserve every existing command name/flag; `--strategy rolling` removed
   from docs not code (§3.1).

## 19. Observability and performance strategy

**[FACT base]**: tracing-subscriber fmt/json; 9 Prometheus series via
`metrics-exporter-prometheus`; `/health` liveness-only; `/metrics` bearer-
gated (untested); app_metric table unbounded; sd_notify READY/STOPPING
hand-rolled, no watchdog; daemon unit `MemoryMax=512M` (unit file
`scripts/sovereign.service`).

**[RECOMMENDATION]**:

1. **Readiness split**: `/healthz` (process up) vs `/readyz` (SQLite write
   probe + engine workers alive + proxy reachable-if-configured + disk
   headroom ≥ threshold). Orchestrator pause-on-storage-errors (§9.3)
   reflected here; systemd `WatchdogSec=` + `sd_notify(WATCHDOG=1)` from
   the engine heartbeat (closes the hand-rolled-notify gap).
2. **Metrics to add** (names, not values): `sovereign_job_queued`,
   `job_runtime_seconds` (histogram), `job_retries_total{class}`,
   `lease_reclaims_total`, `sqlite_busy_retries_total`, `db_write_tx_seconds`
   (histogram), `route_generation_gap`, `cert_days_to_expiry{host}`,
   `probe_failures_total`, `notify_delivery_attempts_total{outcome}`.
   Cardinality guard: labels closed-set only (kind/class/outcome), never
   app/user ids.
3. **Structured logs**: job id + audit correlation id as tracing span
   fields everywhere handlers run; redaction layer for secret-bearing
   fields (single `tracing` filter — test asserts nothing matches
   `SecretString` debug output).
4. **Performance targets — labeled TARGETS, unmeasured** (mission §14
   honesty): reference box = Hetzner CX22 (2 vCPU/4 GiB/NVMe — the already-
   planned Step-9 host per `auto_rollback_integration.rs` header **[FACT]**).
   - job claim tx p95 < 2 ms; claim throughput ≥ 50/s (far above need);
   - deploy end-to-end (image pull excluded) p95 < 10 s;
   - route apply+verify cycle p95 < 3 s (nginx reload), < 1 s (Caddy API);
   - 100 concurrent apps: memory/CPU limits enforced (test: memstress app
   OOMs alone); daemon RSS < 512 MiB unit cap sustained;
   - SQLite: 10k audit inserts/min without BUSY spillover >5 retries;
   - argon2 login verify ≤ 300 ms on reference box (matches OWASP-ish
   params; no numbers claimed beyond the config —
   https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html
   — cite: params chosen ≥ recommended minimums).
   All become CI benchmarks (criterion-style harness, `--bench` gate like
   the existing state_transitions one **[FACT precedent]**) in stage-2.

## 20. Comprehensive testing and benchmarking plan

Existing coverage classified in §5/§6. New test families (ID = roadmap ref):

| ID | Family | Key scenarios | Stage |
|---|---|---|---|
| T1 | Authz conformance | every route × role × scope matrix; cross-tenant 403s; disabled-user all-surface; token revoke immediacy; last-owner protection race | 0 |
| T2 | Secret-delivery negative | post-deploy disk scan for plaintext (systemd dir, journal, logs); unit perms; zeroize check via allocator-poison test | 0 |
| T3 | Update integrity | cosign verify good/bad/unsigned; interrupted swap resume; refuse-downgrade schema; air-gap pub-key mode | 0 |
| T4 | Migration drill | populated DB snapshots @0014/0020/0027 → migrate forward in CI matrix; FK-violation preflight trips loudly not silently | 0 |
| T5 | Retention/prune | prune-after-B1 passes on populated DB; bounded-tx DELETE loop; audit-immutable proof | 0 |
| T6 | Threat-model negatives | hardlink .sov, decompression bomb (size-ratio cap), symlink race post-check, forged webhook replay, SSRF git/url targets incl. 169.254.169.254; + fuzz target for `pack::extract` | 1 |
| T7 | Orchestrator | lease takeover, fencing rejects stale write, idempotency dup submit, cancel-at-step-boundary, ambiguous→inspect path (fake flaky adapter), disk-full stall + readiness flip, schedule catchup policies, two-worker race | 1 |
| T8 | Git/deploy integration | wiremock GitHub/Gitea webhook+poll dedupe against same idempotency key; force-push; deleted ref; monorepo subpath | 2 |
| T9 | Runtime isolation e2e | real-Docker on CX22: limits enforcement, network separation between two apps, port allowlist | 2 |
| T10 | Traffic matrix | engine conformance suite (both engines from one table-driven spec incl. cert swap, unknown-host, reserved ports); already 11 reconciler tests **[FACT]** + lie-inspect covered | 2 |
| T11 | Backup/restore drills | clean-host runbook automated (key unwrap → restore → doctor → readyz); stale-revocation epoch refusal | 2 |
| T12 | Fleet partial failure | agent partition mid-job, report-lost, version mismatch refuse, decommission drains | 3 |
| T13 | ChatOps/notify durability | outbox retry w/ backoff; provider outage queue growth cap; redaction; confirm-replay | 2 |
| T14 | Benchmarks/regression | §19 harness w/ committed baselines; perf cannot regress >2× without a recorded decision | ongoing |
| T15 | Soak + long-run | 72 h daemon w/ scheduled jobs on CX22: RSS growth, table growth w/ retention on, lease churn | 3 |
| T16 | Full-suite re-verification | **first action of next implementation goal**: `cargo test --workspace` green incl. working-tree P1 reconciler (blocked today by dev-disk LNK1318 **[FACT]**) — prerequisite gate for Stage 0 | 0 |

Property tests continue for FSM-shaped things (job transitions incl. —
extend the fd06e66 snapshot-pattern to the job FSM). Crash-injection =
deterministic: kill engine after each checkpoint in a temp-dir harness
(simulate via worker-abort hook, not real SIGKILL, then a separate real-
SIGKILL e2e on CX22).

---

## 21. File-by-file implementation roadmap

Vertical slices, ordered. Files = where the change lands (existing paths
verified; new files proposed). Each slice ends green under §20's relevant
T-series plus `cargo test --workspace` (T16).

**Slice 0-A — full-suite re-verification + commit hygiene (prereq, not a feature)**
- T16 run on free disk (dev profile already mitigated, `Cargo.toml`
  `[profile.dev]` comment); fix only what the run exposes in working-tree
  P0/P1 code (`crates/sovereign-core/src/use_cases/reconcile.rs`,
  `crates/sovereign-storage-sqlite/src/proxy_state.rs`, migrations 0026–
  0027 tests, `crates/sovereign/src/commands_daemon.rs`).

**Slice 0-B — secret delivery (W1/S1)**
- `crates/sovereign-systemd/src/native.rs` — unit generation: drop
  `Environment=K=V`; write 0600 `EnvironmentFile=` under
  `/var/lib/sovereign/creds/` (or LoadCredential path per U8); cleanup on
  stop/archive.
- `crates/sovereign-core/src/ports/runtime.rs` (spec) +
  `crates/sovereign/src/commands_secret.rs` doc fix; zeroize plaintext
  buffers (`secrecy` already a workspace dep **[FACT]**).
- New test: `crates/sovereign-systemd/tests/secret_delivery.rs` (T2).

**Slice 0-C — authorization program (W2, T1)**
- `crates/sovereign-core/src/rbac.rs` — deny-default `from_str`, valid
  login scope set.
- `crates/sovereign-core/src/actor.rs` / new `authorize()` gate fn in core.
- `crates/sovereign/src/daemon.rs` — middleware: enabled+expiry+scope+kind
  per route tier; `daemon_oidc.rs` — JWT validation (B7).
- `crates/sovereign/src/commands.rs`, `commands_user.rs`, `commands_token.rs`
  — pass actor through (B6); storage `app.rs`/`domain.rs` tenancy checks
  (B5) at the same choke style as deployment FSM.
- New tests: `crates/sovereign/tests/authz_matrix.rs`, tenant-isolation
  suite (T1); durable throttle + revoke-on-disable in
  `sovereign-auth`/storage.

**Slice 0-D — update trust + prune + migration drill (W3/W4/W5, T3–T5)**
- `crates/sovereign-update/src/*` — cosign verify (identity-pin),
  interrupted-update reconcile, backup-before-migrate hook.
- `crates/sovereign-storage-sqlite/src/backup.rs` — prune per B1 (audit
  preserved); retention job skeleton (tables other than audit).
- New: `crates/sovereign-storage-sqlite/tests/upgrade_drill.rs` + fixture
  DBs (T4); `.github/workflows/ci.yml` — add drill job.

**Slice 1-A — orchestrator engine (§8, T7)**
- New `crates/sovereign-core/src/use_cases/orchestrator.rs` (job FSM,
  claim/complete/checkpoint domain logic) + `ports/jobs.rs` (JobPort).
- New `crates/sovereign-storage-sqlite/migrations/0028_orchestrator.sql` +
  `src/jobs.rs` impl (claim via `UPDATE…RETURNING`, fencing CAS, BUSY
  retry wrapper in `src/lib.rs` pool layer).
- `crates/sovereign/src/daemon.rs` + `commands_daemon.rs` — engine spawn
  beside prober/reconciler (same CancellationToken; composition-root
  builder refactor A3 first).
- New CLI `crates/sovereign/src/commands_job.rs` (+`cli.rs` enum,
  `sovereign-proto` DTOs, llms.txt regen).
- Migrate existing loops to schedules: prober + reconciler + renewal sweep
  become schedule-materialized work (behavior-identical tests kept).

**Slice 1-B — deploy-as-job + health semantics + .sov hardening (T6, §10)**
- `crates/sovereign/src/commands_deploy*` → enqueue; runtime FSM steps
  write checkpoints; multi-probe startup gate uses
  `DEFAULT_HEALTH_TIMEOUT`; prober covers native deploys
  (`runtime-docker` + `sovereign-systemd` observe methods;
  `ProberSupervisor` reconcile extension).
- `crates/sovereign-pack/src/archive.rs` — hardlink reject, entry/size/
  ratio caps; new fuzz target `fuzz/fuzz_targets/sov_extract.rs`.

**Slice 1-C — webhook wiring + inbox dedupe + git source (§11, T8 start)**
- Wire `sovereign-git` into binary (route group), size cap, inbox,
  idempotent deploy-enqueue; `0030_git_source`; manual `sovereign source
  add/sync`.

**Slice 2-A — Docker isolation (W7, T9)**: `runtime-docker` HostConfig
limits/network/userns from `app.yaml` (`sovereign-core/src/domain/app.rs`
config additions); native unit resource directives in `native.rs`.

**Slice 2-B — traffic completion (T10, §12.2)**: domain verification
gate in reconciler derive; cert-mode arbitration; expiry alerts via
outbox; route timeout/limit fields in `ports/proxy.rs` + both engines
(`proxy-caddy/src/lib.rs`, `proxy-nginx/src/render.rs`).

**Slice 2-C — backup/restore v1 (T11, §15 B2–B3)**: backup set
composition, restore job w/ epoch guard, runbook in README (docs edit
allowed for implementers).

**Slice 3-A — fleet reality (F1–F2, T12)**: agent claim protocol on
`/agent/jobs`, heartbeat+sweeper wiring server FSM, cred kinds
(`0034_fleet`), decommission.

**Slice 3-B — automations + outbound webhooks + promotions (T13, §11.2,
§10.2)**; **Slice 3-C — cloud providers behind CloudPort (Hetzner first)**.
**P2/DEFER items** (§25) intentionally not file-mapped.

## 22. Priorities, dependencies and acceptance gates

Priority mapping (mission §19 taxonomy):
- **P0**: Slices 0-A…0-D (W1–W5 + T16 + secret FSM S2, notify/ssh
  plaintext S4). Production blockers by evidence.
- **P1**: 1-A engine; 1-B/C; 12.2 P1 traffic items; F0/F1 fleet docs+agent
  core; B4/B5 ops.
- **P2**: 2-A…2-C, 3-A fleet jobs, automations, outbound webhooks, pma/FTP
  provisioning, DNS adapters, TUI/UI job views.
- **DEFER**: builds-in-daemon beyond P2 sandbox decision, canary/rolling,
  OPA/ML/export-import/incident/compliance (phase-01/03 docs), ACME
  in-process rewrite (U6), reproducible builds.

Dependency spine (critical path): **0-A → 0-C (authz) → 1-A (engine) →
1-B/1-C → 2-B/2-C → 3-A**; 0-B, 0-D parallel-safe; 2-A after 0-B (both
touch native.rs — sequence to avoid conflict).

Acceptance gates per stage (all must hold; CI-enforced where marked):
- G0: T16 workspace green; T1 authz matrix + T2 disk-scan green in CI;
  prune test green; upgrade-drill matrix green; cosign reject-bad test
  green. **No release until G0.**
- G1: T7 orchestrator suite green incl. fencing/stale-worker; deploy path
  e2e unchanged behavior with job wrapping (existing 11 reconciler + 7
  prober tests still pass **[FACT baseline]**); webhook dedupe test.
- G2: T6/T9/T10/T11 green; readiness endpoint reflects worker/storage/
  disk; §19 benchmark harness committed with baselines.
- G3: T12/T13/T15; fleet demo on two real hosts (CX22 + one more).

## 23. Upgrade and backwards-compatibility plan

- **Schema**: forward-only honored; all Stage-0/1 migrations additive
  (new tables/cols w/ defaults; no rebuilds — W5 rule §17.2). Existing
  DBs at 0027 upgrade cleanly; upgrade-drill CI (T4) proves it before
  release, incl. populated-DB fixtures from each feature era.
- **CLI/API**: no command/flag removed; new `job` verbs additive; Envelope
  gains `schema_version` (readers tolerant). Route tiers documented; the
  authz program *tightens* behavior — flag it as a breaking-security
  change in CHANGELOG: tokens that previously (wrongly) worked everywhere
  will 403 where scope is missing. Mitigation: one-release grace mode
  config `authz.enforce = warn|enforce` (default enforce for new installs,
  warn→enforce upgrade notes for existing) — deliberate, temporary,
  documented deprecation after 1 release (avoid compat shim rot: removal
  is a tracked task, not a maybe).
- **Secrets format**: unchanged (no evidence-backed need). If U8 chooses
  LoadCredential, older systemd hosts keep EnvironmentFile path — both
  formats shipped, capability-detected at install, not DB-migrated.
- **Self-update**: refuse downgrade of `schema_version`-ahead DBs;
  binary rollback never promises schema rollback (unit files updated by a
  newer release remain compatible because new columns are ignored by old
  code paths only where additive — enforce "additive" rule to keep this
  true). Restore-after-rollback: run restore job from pre-update snapshot
  (B5 hook) — the documented recovery path.
- **Fleet version skew**: agent refuses jobs from newer protocol major
  (version handshake F1); control plane marks server
  `agent_outdated` (metric + alert), never silently dispatches.

## 24. Risks, trade-offs and unresolved decisions

Risks: (R1) authz tightening breaks single-operator installs' muscle
memory → grace mode above; (R2) orchestrator over-engineering → scope
discipline: job+schedule+inbox+outbox only, no DAG engine until a real
multi-step job demands it; (R3) SQLite write contention with engine+HTTP
load → mitigated by short tx + BUSY wrapper + benchmark G2, watch
`sqlite_busy_retries_total`; (R4) certbot dependency (sovereign-le) is
external software on host → documented, sandboxed invocation only (it
already runs via shells **[FACT]**); (R5) working tree is large &
uncommitted → Slice 0-A gate before anything else; (R6) dev-box disk
constraints blocked prior verification → CI drill job is the real gate,
not local runs.

Trade-offs accepted: at-least-once + idempotency vs exactly-once fantasy
(mission §5); denylist ports vs allowlist upstreams (justified: ephemeral
host ports, § `ports/proxy.rs` comment **[FACT]**); certbot vs in-process
ACME (working code beats rewrite); audit-forever vs retention (disk growth
budget accepted until B1-(a) designed); cosign identity-pin (needs network
at verify; air-gap mode via embedded key fallback, U11).

Unresolved questions (owner = next goals; each needs a spike or product
call): U1 job-handler registry in core vs bin wiring depth; U2 lease
duration default (900 s deploy precedent vs job-kind-specific); U3 whether
StoragePort splits before or with JobPort (A1; suggest with, per aggregate);
U4 cron parser dep vs subset (§8.4); U5 domain-verification sufficiency of
HTTP-01-as-proof for non-ACME hosts; U6 certbot → in-process ACME timing;
U7 Windows support story for master.key ACLs (platform claims? `#[cfg(windows)]`
paths exist in `commands_daemon.rs` **[FACT]** but secrets are unix-only);
U8 EnvironmentFile vs LoadCredential default mix (distro floor); U9 where
cert private keys physically live (DB ciphertext vs files) — verify before
B2; U10 security_epoch authority file vs DB; U11 update trust default mode
(identity-pin online vs embedded key); U12 `VACUUM INTO` path-interpolation
exact exploitability spike (`backup.rs`; likely low, confirm); U13 chatops
DDL vs migrations actual diff; U14 does anything consume `app_metric` today
(§2.2 tables suggest writers only).

## 25. Explicit non-goals

Not doing, and why: Kubernetes/Helm integration; external Postgres/MySQL
control-plane; mandatory Redis/queue; multi-region active-active; OPA/policy
engine, ML anomaly detection, log shipping, compliance/incident command
suites (phase-01/03 ambitions without current demand — DEFER honestly);
in-process ACME rewrite; rolling/canary deploys (needs weighted routes
first); arbitrary-script automations (RCE surface); hosted multi-tenant
SaaS posture (product is self-hosted single-admin-per-tenant-cloud;
tenant isolation fixes are for that model); "10000x" marketing claims;
performance numbers presented as measured (§19 all labeled targets);
formal certification claims from structure/tests (§16 honesty rule);
Windows as a first-class production platform until U7 resolves.

## 26. Evidence required for production-readiness claims

Claim → required artifact (none may be asserted from code reading alone):
1. "Secure tenant isolation" → T1 matrix green in CI + cross-tenant pen
   report (internal red-team pass documented in `docs/` is enough).
2. "Secrets encrypted at rest, never leaked" → T2 disk-scan + journal-scan
   green on both runtimes + backup decrypt-requires-key drill (B2).
3. "Reliable operations survive crashes" → T7 suite + T4 upgrade drill +
   T11 restore drill artifacts (logs + checksums) attached to release.
4. "Supply-chain verified updates" → cosign verify step in binary
   (T3 green) + transparency log entries for published releases
   (https://docs.sigstore.dev/logging/overview/).
5. "Production performance" → §19 benchmark baselines from reference box
   CX22 committed + G2 gate; no number shipped without a run log.
6. "Continuous health & auto-recovery" → existing prober tests + native
   coverage (1-B) + 72 h soak (T15) report.
7. "Fleet capable" → T12 suite + two-host demo (Slice 3-A acceptance);
   until then README says registry-only (F0). **[FACT: today it must.]**
8. "Backwards compatible upgrades" → T4 matrix green across supported
   release floor (define floor = last 2 minor releases) + §23 grace-mode
   removal recorded.

Production readiness = all of 1–8 evidenced on the tagged commit; the plan's
completion here is **not** such a claim.

---

*End of plan. Investigation basis: README/llms.txt, docs/ (architecture,
architecture-v2, phase-00/0.6/01/02/03, tech-stack, ADRs, delta), all 22
crates (core ports/use-cases/domain/state; storage adapter incl. every
migration 0001–0027; runtime-docker; both proxy engines; secrets-age;
systemd; pack; git; auth; chatops; notify; cloud; update; doctor;
observability; proto; tui; ui), sovereign binary (cli/daemon/
daemon_oidc/commands_*), CI workflows, fuzz setup, working-tree P0/P1
traffic code and its tests. Executed during planning: read-only greps/
reads, file listings, workflow inspection. NOT executed: builds, tests,
migrations, service installs, destructive ops (per mission §21; prior-
session targeted test runs of the reconciler suite are recorded in §2.4).*
