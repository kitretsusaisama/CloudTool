# Sovereign Application Runtime

**Single-binary, self-hosted, CLI-first deployment runtime.** Apache 2.0, EU-sovereign, 80-150 MB RSS, fits in a 512 MB VPS.

```bash
curl -sSf sovereignruntime.dev/install.sh | sh   # 60 seconds
sovereign deploy                                   # 5 minutes to a live URL
```

---

## Table of Contents

- [What is Sovereign?](#what-is-sovereign)
- [Features](#features)
- [Status](#status)
- [Quickstart](#quickstart)
- [CLI Reference](#cli-reference)
- [Dry Run](#dry-run)
- [Architecture](#architecture)
- [Workspace Layout](#workspace-layout)
- [Deploy Modes](#deploy-modes)
- [Secrets Management](#secrets-management)
- [Backup & Restore](#backup--restore)
- [Telegram Chatops](#telegram-chatops)
- [User Management & RBAC](#user-management--rbac)
- [Self-Update](#self-update)
- [Diagnostics](#diagnostics)
- [Building from Source](#building-from-source)
- [Configuration](#configuration)
- [The Invariants](#the-invariants)
- [License](#license)

---

## What is Sovereign?

Sovereign is a deployment runtime that replaces Docker Compose, Traefik, Portainer, and your DevOps team with a single Rust binary. It runs on any VPS (Hetzner CX22, OVH, your basement server) and manages your apps with:

- **One binary** — no Docker, no Kubernetes, no Node.js
- **One SQLite file** — append-only audit log, WAL mode, atomic migrations
- **One CLI** — `sovereign deploy` builds, routes, health-checks, and serves
- **Zero dependencies** — runs on Ubuntu 22.04 LTS, Debian 12, Alpine 3.20

---

## Features

### Core (V0)

| Feature | Command | Description |
|---------|---------|-------------|
| **Framework Detection** | `sovereign init` | Auto-detects FastAPI, Flask, Django, Next.js, Nuxt, SvelteKit, Remix, Express, Go, Rails, Laravel, Astro, Phoenix, Deno, Static, Generic |
| **Docker Deploy** | `sovereign deploy` | Pull image, create container, health check, Caddy route — all in one command |
| **Native Deploy** | `sovereign deploy` (native mode) | Extract binary from .sov archive, install systemd unit, allocate port — no Docker required |
| **Blue-Green Rollback** | `sovereign rollback` | One-command rollback to previous healthy deployment or specific version |
| **Secret Management** | `sovereign secret set/list/rotate` | Age-encrypted, zero-disk secrets injected as env vars at deploy time |
| **Backup & Restore** | `sovereign backup create/list/verify/restore` | SQLite VACUUM INTO snapshots; `pg_dump` for apps that declare a `database:` block |
| **Caddy Auto-TLS** | `sovereign domain add` | Automatic HTTPS via Caddy reverse proxy (V0: Caddy's internal CA) |
| **Self-Update** | `sovereign update check/apply/rollback` | SHA-256 verified, atomic binary swap with rollback |
| **Diagnostics** | `sovereign doctor` | 21-check diagnostic engine (binary, storage, runtime, proxy, secrets, system, network) — `basic` level ships today; `standard`/`full`/`paranoid` are V1+ |
| **Log Streaming** | `sovereign logs` | Docker and systemd-journal logs with redaction, `--since`, `--grep`, JSON output, and follow |
| **Guarded App Exec** | `SOVEREIGN_ALLOW_EXEC=1 sovereign exec` | Opt-in argv-only Docker exec with RBAC, audit, environment scrubbing, timeout, and output bounds |
| **Fleet Status** | `sovereign status` | Overview of all apps with deployment status |
| **App Validation** | `sovereign validate` | Schema check for app.yaml before deploy |
| **Notification Channels** | `sovereign notify channel` | 10 alert channels: log, webhook, Slack, Discord, Telegram, email, PagerDuty, Opsgenie, Signal, ntfy |

### V0.6 (Hosting Control Plane)

| Feature | Command | Description |
|---------|---------|-------------|
| **System Services** | `sovereign service install/remove/status/restart` | Manage nginx, MySQL, MariaDB, Redis, vsftpd, Let's Encrypt, phpMyAdmin via apt + systemd |
| **User Management** | `sovereign user add/list/disable/enable/whoami` | Multi-user with RBAC (Owner, Admin, Developer, Viewer) |
| **API Tokens** | `sovereign token create/list/revoke` | Scoped tokens with TTL, SHA-256 hashed |
| **Daemon** | `sovereign daemon start/install/status/logs` | Axum HTTP server with webhook handling, health checks, Telegram poller |
| **Telegram Chatops** | `sovereign chatops init/start/revoke/bindings` | 13 commands, confirmation keyboards, natural language intents, per-user rate limiting |
| **Webhook Deploy** | POST /webhook/{app} | HMAC-SHA256 verified, auto-deploy windows, rate limiting |
| **Native Runtime** | Deploy mode `native` | Binary extraction from .sov archives, systemd unit lifecycle, port allocation |

### Infrastructure

| Component | Crate | Description |
|-----------|-------|-------------|
| **Domain Layer** | `sovereign-core` | Use cases, domain types, RBAC, storage port trait |
| **SQLite Storage** | `sovereign-storage-sqlite` | sqlx with forward-only migrations, append-only audit |
| **Docker Runtime** | `sovereign-runtime-docker` | bollard integration, container lifecycle |
| **Caddy Proxy** | `sovereign-proxy-caddy` | Admin API, route management, TLS |
| **Secrets (age)** | `sovereign-secrets-age` | X25519 identity, Argon2id KDF, XChaCha20-Poly1305 |
| **Backup** | `sovereign-backup` | VACUUM INTO snapshots, integrity checks, `pg_dump` for apps with a `database:` block |
| **Auth** | `sovereign-auth` | Password hashing (argon2id), API tokens, RBAC |
| **Pack/Unpack** | `sovereign-pack` | .sov archive format (tar.zst) |
| **Git Ops** | `sovereign-git` | Clone, checkout, ls-remote via git binary |
| **Systemd** | `sovereign-systemd` | Unit lifecycle, port allocator, native deploy |
| **Doctor** | `sovereign-doctor` | 5-level diagnostic engine; 21 checks ship in the basic level |
| **Update** | `sovereign-update` | Self-update with SHA-256 verification |
| **Chatops** | `sovereign-chatops` | Telegram bot, commands, SQLite stores |
| **Let's Encrypt** | `sovereign-le` | certbot wrapper, renewal timer, DNS-01 providers |
| **Observability** | `sovereign-observability` | tracing + Prometheus /metrics |
| **Notifications** | `sovereign-notify` | 10 alert channels |

---

## Status

This is an active pre-1.0 project. The tables below say what is
implemented **today**, not what the design documents promise. Where
a phase document and this file disagree, this file is the one that is
true.

| Area | State | Notes |
|------|-------|-------|
| Framework detection | Shipped | 17 frameworks, ~60 tests |
| SQLite storage | Shipped | 22 migrations, append-only audit, OCC |
| Deploy (Docker, pull mode) | Shipped | Blue-green; ephemeral host ports |
| Deploy (native / `.sov`) | Shipped | systemd unit + port allocation |
| Rollback | Shipped | By insertion order, not timestamp |
| Encrypted secrets | Shipped | age X25519 + Argon2id-wrapped master key |
| Backup / verify / restore | Shipped | SQLite `VACUUM INTO`; `pg_dump` for apps that declare a `database:` block |
| Caddy routing | Shipped | Route add/remove; V0 uses Caddy's internal CA |
| Doctor (basic) | Shipped | 21 checks; `--level standard` is V1+ |
| Auto-rollback | Shipped | The daemon probes each healthy deployment and rolls back after 3 failures |
| Self-update | Shipped | Manifest + SHA-256 + atomic swap; a broken update is rolled back automatically |
| Telegram chatops | Shipped | Poller, working binding flow, 13 commands, confirmation keyboards, per-user rate limiting, role-aware RBAC |
| Users, tokens, RBAC | Shipped | argon2id + scoped tokens, RBAC enforced on mutating commands |
| OIDC / SSO | Shipped | Google and GitHub OIDC flows (no SCIM); see [docs/plans/features/04-oidc.md](./docs/plans/features/04-oidc.md) |
| Auto-pull | Shipped | Webhook and polling-driven image updates with rollback; see [docs/plans/features/05-auto-rollback.md](./docs/plans/features/05-auto-rollback.md) |
| Fleet management | Partial | Atomic enrollment, protocol-aware sessions, per-host agent instance fencing, recoverable command delivery, restricted Docker/Podman inspect/log/stop operations, and a durable remote deployment intent saga; remote image transfer/create/start, health execution, remote proxy promotion, compensation execution, deploy/rollback and two-host G3 qualification remain open; see [docs/plans/features/11-fleet.md](./docs/plans/features/11-fleet.md) and [the P11 deployment saga report](./docs/runtime/P11-deployment-saga.md) |
| Cloud provisioning | Partial | Hetzner source path and local verification implemented; Rust workspace compilation, credential-backed live provisioning, and crash-recovery qualification remain open; see [docs/plans/features/12-cloud.md](./docs/plans/features/12-cloud.md) |
| Observability and release qualification | Partial | Readiness/watchdog, bounded operational metrics, benchmark gates, protocol compatibility checks, and a fail-closed soak harness with repository-owned deploy/cancel/retention driver are implemented; measured baselines, Rust qualification, live fault injection, dedicated-host configuration, and 24-hour evidence remain open; see [docs/plans/features/13-observability-release.md](./docs/plans/features/13-observability-release.md) |
| System services | Partial | 7 apt/systemd adapters, RBAC-gated; no mockable trait layer, no capability sandbox |
| Let's Encrypt (system vhosts) | Shipped | certbot wrapper, daily renewal timer, Cloudflare/Route 53 DNS-01; the app fleet's TLS is Caddy's |
| phpMyAdmin vhosts | Shipped | Per-user vhost, per-user htpasswd, one database per config |
| FTP jails | Shipped | Per-app vsftpd jail, chroot-validated, one-time passwords |
| Notification channels | Shipped | 10 adapters |
| TUI / web UI | Partial | Read-only dashboard panes |
| MCP server | Partial | 19-tool registry and hardened legacy 2025-03-26 transport; current 2026-07-28 MCP protocol, durable backup worker, Rust build/test, and live client conformance remain open; see [docs/mcp.md](./docs/mcp.md) |
| **Not started** | — | DR export/import |

**Known limitations** (all documented in
[`CHANGELOG.md`](./CHANGELOG.md)):

- Only `bluegreen` is a supported deploy strategy; `rolling` and
  `recreate` are rejected with a clear error rather than silently
  coerced.
- `sovereign backup create --app <name>` backs up the app's
  PostgreSQL database only if the app declares a `database:` block in
  `app.yaml`; otherwise it backs up the app's Sovereign state and
  says so. The backup's `target` column always names what was
  captured.
- `sovereign chatops` needs a real Telegram bot token; the binding
  flow requires the user to exist in the control plane first.
- `sovereign-git` is groundwork for the `build` deploy mode and is
  not yet wired into the binary.
- The system-service command installs packages as the account you
  run it as; there is no capability sandbox and no per-service
  allow-list yet. See
  [`docs/security/system-service-isolation.md`](./docs/security/system-service-isolation.md).
- The doctor ships the `basic` level only, and its `network` group
  checks the **system servers'** certificates — the renewal timer,
  the expiry of the certificates Sovereign issued, and the DNS-01
  credentials the renewals depend on. The **app fleet's** TLS is
  Caddy's, and is not checked here.
- `sovereign service le …` only runs on Linux. It writes
  `/etc/nginx/snippets`, `/var/lib/sovereign` and
  `/etc/systemd/system`, and drives certbot and systemd — on another
  platform it refuses with a reason rather than scattering
  directories across the filesystem.
- The operator-facing documents are checked against the CLI by a
  test, so a command or flag that does not exist fails the build
  rather than being discovered at 3am. Sections that describe
  unbuilt features are marked **"Not built yet (V1)"**.

---

## Quickstart

### Fresh VPS (Hetzner CX22, Ubuntu 22.04)

```bash
# Install Sovereign
curl -sSf https://install.sovereignruntime.dev | sh

# Navigate to your app
cd /srv/myapp

# Initialize (auto-detects framework)
sovereign init

# Set up master key
sovereign login

# Deploy (Docker mode)
sovereign deploy --image nginx:alpine

# Check status
sovereign status

# View logs
sovereign logs --app myapp --follow
```

### Native Mode (No Docker)

```bash
# Initialize with native deploy mode
sovereign init --name myapp

# Edit app.yaml: set source.deploy_mode to "native"

# Create a .sov archive with your binary
# (tar.zst format with manifest.json, binary, config/)

# Deploy native
sovereign deploy --app myapp \
  --image ./myapp.sov \
  --native-binary ./myapp \
  --native-exec-start "./myapp --port {port}"
```

### One-Shot (CI/CD)

```bash
curl -sSf https://install.sovereignruntime.dev | sh
cd myapp
sovereign init && sovereign login && sovereign deploy
```

---

## CLI Reference

### App Management

| Command | Description |
|---------|-------------|
| `sovereign init` | Detect framework, write app.yaml |
| `sovereign init --framework fastapi` | Force specific framework |
| `sovereign init --name myapp --port 8000` | Custom name and port |
| `sovereign validate [app.yaml]` | Validate app.yaml schema |
| `sovereign status` | Show all apps |
| `sovereign status --app myapp` | Show specific app |

### Deployment

| Command | Description |
|---------|-------------|
| `sovereign deploy --app myapp` | Deploy with app.yaml settings |
| `sovereign deploy --app myapp --image nginx:alpine` | Override image |
| `sovereign deploy --app myapp --wait` | Wait for healthy |
| `sovereign deploy --app myapp --strategy rolling` | Deployment strategy |
| `sovereign deploy --app myapp --no-lock` | Skip sovereign.lock |
| `sovereign deploy --app myapp --dry-run` | Preview without executing |

### Native Deploy

| Command | Description |
|---------|-------------|
| `sovereign deploy --app myapp --image ./app.sov` | Deploy from .sov archive |
| `sovereign deploy --app myapp --native-binary ./myapp` | Binary path in archive |
| `sovereign deploy --app myapp --native-exec-start "./myapp --port {port}"` | Exec start template |

### Rollback

| Command | Description |
|---------|-------------|
| `sovereign rollback myapp` | Rollback to previous healthy |
| `sovereign rollback myapp --to <deployment-id>` | Rollback to specific version |
| `sovereign rollback myapp --list` | List healthy deployments |
| `sovereign rollback myapp --list --limit 5` | Limit list output |

### Secrets

| Command | Description |
|---------|-------------|
| `sovereign secret set DATABASE_URL --app myapp` | Set secret (reads from stdin) |
| `sovereign secret list myapp` | List secret keys (values never shown) |
| `sovereign secret rotate DATABASE_URL --app myapp` | Rotate secret value |

### Backup

| Command | Description |
|---------|-------------|
| `sovereign backup create --app myapp` | Create backup snapshot |
| `sovereign backup list` | List all backups |
| `sovereign backup verify <backup-id>` | Verify backup integrity |
| `sovereign backup restore <backup-id> --to /path` | Restore backup |
| `sovereign backup prune --keep-last 7` | Prune old backups (keep N most recent) |

### Logs & Status

| Command | Description |
|---------|-------------|
| `sovereign logs myapp` | Show last 100 lines |
| `sovereign logs myapp --tail 50` | Show last 50 lines |
| `sovereign logs myapp --follow` | Follow log stream |
| `sovereign logs myapp --since 15m --grep error --json` | Filter redacted log entries and emit JSON lines |
| `SOVEREIGN_ALLOW_EXEC=1 sovereign exec myapp -- printenv PATH` | Run a bounded non-interactive command (opt-in) |
| `sovereign status` | Fleet status overview |
| `sovereign server list` | List enrolled worker hosts and control-plane status |
| `sovereign server inspect <host> --app-id <UUID> --deployment-id <UUID>` | Inspect actual runtime state for a deployment on its originating worker |
| `sovereign server stop <host> --app-id <UUID> --deployment-id <UUID>` | Stop a verified remote deployment after confirmation |

Remote log retrieval is intentionally disabled in this increment: the legacy worker path persists log results before secret redaction. It will remain unavailable until the worker redacts logs before acknowledging them into the durable command ledger.

Exec is an administrative operation, not a sandbox. It is disabled by default, requires `AppExec` authorization (Owner/Admin by default), runs non-interactively in the target container, and has bounded time/output. Container images must provide coreutils-compatible `/usr/bin/env` and `/usr/bin/timeout`; the runtime fails closed when those fixed-path supervisors are absent. The daemon must be restarted after changing `SOVEREIGN_ALLOW_EXEC`.

### Domain & TLS

| Command | Description |
|---------|-------------|
| `sovereign domain add api.example.com --app myapp` | Add hostname route |
| `sovereign domain list --app myapp` | List hostnames for app |

### Users & Tokens

| Command | Description |
|---------|-------------|
| `sovereign user add alice@example.com --role admin` | Add user |
| `sovereign user list` | List all users |
| `sovereign user disable alice@example.com` | Disable user |
| `sovereign user enable alice@example.com` | Enable user |
| `sovereign user unlock alice@example.com` | Clear a login lockout |
| `sovereign user set-password alice@example.com` | Set/change user password (reads from stdin) |
| `sovereign user whoami` | Show current user |
| `sovereign token create mytoken --scopes "app.deploy,secret.read"` | Create API token |
| `sovereign token list` | List tokens |
| `sovereign token revoke mytoken` | Revoke token |

### Telegram Chatops

| Command | Description |
|---------|-------------|
| `sovereign chatops init --user alice@example.com` | Generate binding code |
| `sovereign chatops start --token <bot-token>` | Start Telegram poller |
| `sovereign chatops revoke --user alice@example.com` | Revoke binding |
| `sovereign chatops bindings` | List active bindings |

### Daemon

| Command | Description |
|---------|-------------|
| `sovereign daemon start` | Start HTTP server |
| `sovereign daemon start --listen 0.0.0.0:8443` | Custom listen address |
| `sovereign daemon install` | Install systemd unit |
| `sovereign daemon status` | Check daemon status |
| `sovereign daemon logs --lines 100` | Show daemon logs |

### System Services

| Command | Description |
|---------|-------------|
| `sovereign service install nginx` | Install nginx |
| `sovereign service remove nginx` | Remove nginx |
| `sovereign service status nginx` | Check nginx status |
| `sovereign service restart nginx` | Restart nginx |
| `sovereign service validate nginx` | Validate config (nginx -t) |
| `sovereign service list` | List all managed services |

### Let's Encrypt (system servers)

Caddy already does automatic TLS for the **app fleet** — that is
`tls internal` in the Caddyfile. The *system* servers (the
operator's own nginx vhosts, the phpMyAdmin vhost) need real
Let's Encrypt certificates, and this is the one command for it.

| Command | Description |
|---------|-------------|
| `sovereign service le issue --domain pma.example.com --service phpmyadmin` | Issue a certificate, install it into the service, register the renewal timer |
| `sovereign service le issue --domain example.com --staging` | Rehearse against the staging endpoint (untrusted certs, **no rate limit**) |
| `sovereign service le issue --domain '*.example.com' --dns-provider cloudflare` | Issue a wildcard over DNS-01 |
| `sovereign service le renew --all` | Renew every certificate certbot knows about |
| `sovereign service le renew --dry-run` | Rehearse the renewal without renewing |
| `sovereign service le dns set --provider cloudflare --token <t>` | Store the DNS-01 credentials |
| `sovereign service le dns list` | Show which providers are configured |
| `sovereign service le timer` | Show the renewal timer's status |

**What `issue` actually does**, in order: the ACME webroot and its
nginx challenge block are set up, certbot runs, the TLS material is
written into the service's configuration, the renewal timer is
registered and enabled, and the server is reloaded.

> A certificate on disk is not a certificate **in use**. For
> phpMyAdmin the vhost is re-rendered with the TLS block — and if
> that fails, the command reports the failure rather than claiming
> success.

**The renewal timer** is `sovereign-le-renew.timer`:
`OnCalendar=daily`, `Persistent=true` (so a host that was powered off
still renews), `RandomizedDelaySec=3600` (so a fleet does not hit
the CA's rate limiter all at once). Its body calls
`sovereign service le renew --all`, so the renewal goes through
Sovereign's own path and the deploy hook fires.

**The DNS-01 token** is written to a 0600 file under
`/etc/sovereign/le/`, never onto a command line — an API token in
`ps` is an API token in every user's process list.

> Let's Encrypt **rate-limits** issuance. Use `--staging` for the
> first run: staging issues untrusted certificates but has no quota.

### Hosting control plane

| Command | Description |
|---------|-------------|
| `sovereign phpmyadmin link <app> --user <email>` | Write a per-user phpMyAdmin vhost (own htpasswd, own config, one database) |
| `sovereign phpmyadmin status` | Show whether phpMyAdmin is installed and a vhost is enabled |
| `sovereign phpmyadmin unlink <app> --user <email>` | Remove the per-user vhost |
| `sovereign ftp grant <app> --user <email>` | Create a chrooted FTP jail and issue a one-time password |
| `sovereign ftp list` | List the FTP jails |
| `sovereign ftp revoke <app> --user <email>` | Remove the FTP jail |

> An FTP grant prints the password **once** — only its hash goes on
> disk — and the password is hashed with `openssl passwd -6` reading
> from stdin, so it never appears in `ps`. The jail config is
> validated before it is written: a config without
> `chroot_local_user=YES` and `allow_writeable_chroot=YES` is
> refused, because a non-chrooted FTP user can read outside its home.

### Self-Update

| Command | Description |
|---------|-------------|
| `sovereign update check` | Check for updates |
| `sovereign update apply` | Download and install |
| `sovereign update rollback` | Rollback to previous version |
| `sovereign update history` | Show update history |

### Diagnostics

| Command | Description |
|---------|-------------|
| `sovereign doctor` | Run basic checks (V0) |
| `sovereign doctor --fix` | Run the auto-fixes the failing checks offer, then re-verify |
| `sovereign doctor --report /path` | Write markdown report |
| `sovereign doctor --json` | JSON output |

### Utilities

| Command | Description |
|---------|-------------|
| `sovereign completions bash` | Generate bash completions |
| `sovereign completions zsh` | Generate zsh completions |
| `sovereign completions fish` | Generate fish completions |
| `sovereign man /usr/local/share/man/man1/` | Install man pages |
| `sovereign version` | Show version |

### Notifications

| Command | Description |
|---------|-------------|
| `sovereign notify channel add <label> --kind <KIND> --config <JSON>` | Add a channel (log, webhook, slack, discord, telegram, email, pagerduty, opsgenie, signal, ntfy) |
| `sovereign notify channel list` | List configured channels |
| `sovereign notify channel remove <id>` | Disable a channel |
| `sovereign notify channel test <id>` | Send a synthetic event through a channel |

---

## Dry Run

Every mutating command accepts the global `--dry-run` flag. It prints
what the command *would* do and exits 0 without touching the host:

```console
$ sovereign --dry-run deploy --app myapp --image nginx:alpine
would deploy myapp with image nginx:alpine
(dry run: nothing was changed)
```

Read-only commands (`status`, `logs`, `doctor`, `list`) are
unaffected — there is nothing to preview, so they run normally.

In JSON mode the plan is returned as a `dry_run` envelope:

```json
{
  "status": "ok",
  "exit_code": 0,
  "data": { "dry_run": true, "would": "deploy myapp with image nginx:alpine" },
  "ts": "2026-10-21T02:06:46Z"
}
```

---

## Architecture

### Hexagonal Architecture

Sovereign uses hexagonal (ports & adapters) architecture:

```
┌─────────────────────────────────────────────────────┐
│                    CLI (sovereign)                    │
│  ┌─────────────┐  ┌──────────────┐  ┌────────────┐  │
│  │  commands_*  │  │   daemon     │  │  chatops   │  │
│  └──────┬──────┘  └──────┬───────┘  └─────┬──────┘  │
│         │                │                │          │
│  ┌──────▼────────────────▼────────────────▼──────┐  │
│  │              sovereign-core                     │  │
│  │  ┌────────────┐  ┌────────────┐  ┌──────────┐ │  │
│  │  │ use_cases  │  │   domain   │  │   rbac   │ │  │
│  │  └────────────┘  └────────────┘  └──────────┘ │  │
│  │  ┌────────────────────────────────────────┐   │  │
│  │  │              ports (traits)             │   │  │
│  │  │  StoragePort │ RuntimePort │ ProxyPort  │   │  │
│  │  └────────────────────────────────────────┘   │  │
│  └───────────────────────────────────────────────┘  │
│                      │                               │
│  ┌───────────────────▼───────────────────────────┐  │
│  │              adapters (crates)                  │  │
│  │  sovereign-storage-sqlite │ sovereign-runtime-docker │
│  │  sovereign-proxy-caddy    │ sovereign-secrets-age    │
│  │  sovereign-backup         │ sovereign-systemd        │
│  └───────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────┘
```

### Data Model

**Core Tables:**

| Table | Purpose |
|-------|---------|
| `app` | App definitions with deploy mode, env, source config |
| `deployment` | Deployment history with status machine |
| `audit_event` | Append-only audit log (UPDATE/DELETE rejected by trigger) |
| `secret` | Encrypted secrets per app |
| `backup` | Backup metadata |
| `domain` | Hostname → app routing |
| `server` | Server registry |
| `service` | System service registry |
| `user` | User accounts with roles |
| `api_token` | API token hashes |
| `chatops_binding` | Telegram chat → user bindings |
| `chatops_binding_code` | One-time binding codes |

**State Machines:**

- **Deployment:** Pending → Building → Pushing → Starting → Healthy | Failed
- **App Status:** Active → Draining → Archived
- **Secret:** Active → Rotating → Archived

### Deploy Flow

```
sovereign deploy --app myapp
       │
       ├─ 1. Open SQLite storage
       ├─ 2. Resolve app by name
       ├─ 3. Check deploy_mode
       │     ├─ Pull/Build/Pack → Docker path
       │     └─ Native → systemd path
       │
       ├─ Docker path:
       │     ├─ 4. Connect Docker runtime
       │     ├─ 5. Pull image
       │     ├─ 6. Create container (port 8080 → 127.0.0.1)
       │     ├─ 7. Start container
       │     ├─ 8. Health probe (HTTP GET /health)
       │     ├─ 9. Push Caddy route
       │     └─ 10. Write sovereign.lock
       │
       └─ Native path:
             ├─ 4. Ensure app directories
             ├─ 5. Extract binary from .sov archive
             ├─ 6. Allocate port (49152-65535)
             ├─ 7. Install systemd unit
             └─ 8. Return URL
```

---

## Workspace Layout

```
crates/
  sovereign/                    Binary (clap, tokio, mimalloc/jemalloc)
  sovereign-core/               Domain types, use cases, port traits
  sovereign-storage-sqlite/     SQLite storage with migrations
  sovereign-runtime-docker/     Docker runtime (bollard)
  sovereign-proxy-caddy/        Caddy reverse proxy
  sovereign-secrets-age/        Age encryption for secrets
  sovereign-backup/             Backup & restore
  sovereign-auth/               Password hashing, tokens, RBAC
  sovereign-systemd/            Systemd unit lifecycle
  sovereign-le/                 Let's Encrypt (certbot, renewal timer, DNS-01)
  sovereign-pack/               .sov archive format
  sovereign-git/                Git operations
  sovereign-chatops/            Telegram bot
  sovereign-doctor/             Diagnostic engine
  sovereign-update/             Self-update
  sovereign-observability/      Tracing & metrics
  sovereign-notify/             Alert channels
  sovereign-proto/              REST/JSON DTOs

docs/
  architecture.md               System architecture
  tech-stack.md                 Crate versions & rationale
  phase-00-mvp.md               V0 specification
  phase-0.6.md                  V0.6 hosting control plane
  phase-01-v1.md                V1 specification
  doctor.md                     Diagnostic engine spec
  operations-runbook.md         Production operations
  product-ux.md                 CLI/TUI design
  negative-prompt.md            Anti-patterns
  decision-records.md           Architecture decisions

scripts/
  install.sh                    One-liner installer
  sovereign.service             Systemd unit file
  sovereign.toml                Default config
```

---

## Deploy Modes

### Pull Mode (Default)

```yaml
name: myapp
framework: fastapi
port: 8000
health_path: /health
image: ghcr.io/me/api:v1.2.3
source:
  deploy_mode: pull
```

CI builds the image, pushes to registry. Sovereign pulls and deploys.

**Ports.** `port` is the port your app listens on *inside* the
container. The runtime publishes it on an ephemeral loopback port and
records it on the deployment row, so two versions of the same app can
run at once — that is what makes the blue-green strategy (the old
version keeps serving until the new one passes its health check)
possible. The reverse proxy, the health probe, and
`sovereign domain add` all read that recorded port; nothing is
hardcoded to 8080.

### Build Mode

```yaml
source:
  deploy_mode: build
  repo: https://github.com/me/myapp
  branch: main
```

Sovereign clones the repo and builds the image locally.

### Pack Mode

```yaml
source:
  deploy_mode: pack
  repo: https://github.com/me/myapp
```

CI packs a .sov archive, sovereign unpacks and deploys.

### Native Mode

```yaml
source:
  deploy_mode: native
```

No Docker required. Sovereign extracts a binary from a .sov archive and installs it as a systemd service.

---

## Secrets Management

```bash
# Set a secret (reads from stdin)
echo "postgresql://user:pass@localhost/db" | sovereign secret set DATABASE_URL --app myapp

# List secret keys (values never shown)
sovereign secret list myapp

# Rotate a secret
sovereign secret rotate DATABASE_URL --app myapp
```

**How it works:**
1. Secrets are encrypted with age (X25519 + XChaCha20-Poly1305)
2. Master key is wrapped with Argon2id (64 MiB, t=3, p=1)
3. At deploy time, secrets are decrypted and injected as env vars
4. Plaintext never touches disk — only exists in container memory

---

## Backup & Restore

```bash
# Create backup
sovereign backup create --app myapp

# List backups
sovereign backup list

# Verify integrity
sovereign backup verify <backup-id>

# Restore
sovereign backup restore <backup-id> --to /var/lib/sovereign/myapp.db
```

**How it works:**
1. Uses SQLite's `VACUUM INTO` for atomic snapshots
2. SHA-256 checksums for integrity verification
3. Metadata stored in `backup` table
4. Live-restore rejected in V0 (safety)

**What a backup covers.** The `target` column on every backup row
says what was actually captured:

| Target | Contents |
|--------|----------|
| `state` | The whole control-plane database |
| `app:<name>` | That app's config, encrypted secrets, deployment history, audit trail |
| `postgres:<name>` | A `pg_dump` of that app's PostgreSQL database |

An app that keeps its data in PostgreSQL must say so in `app.yaml`:

```yaml
database:
  type: postgres
  url_ref: DATABASE_URL   # the secret holding the connection URL
```

`sovereign backup create --app shop` then runs
`pg_dump --format=custom` against that database. If `pg_dump` is not
installed, the secret is missing, the URL is unparseable, or the dump
fails, the command **fails loudly and says "Nothing was backed
up."** — there is no path that reports success for a database it did
not dump. The password is passed through `PGPASSWORD`, never on the
command line, so it does not show up in `ps`.

An app with no `database:` block gets a backup of its Sovereign state
only; the output says so explicitly.

> A `pg_dump` is restored into a *database*, not into a file path.
> `sovereign backup restore` refuses one and tells you to run
> `pg_restore --dbname=<db> --clean --if-exists <dump>` instead.

---

## Telegram Chatops

```bash
# Generate binding code
sovereign chatops init --user alice@example.com
# → Binding code: 482913
# → Share: https://t.me/sovereign_bot?start=482913

# Start the bot
sovereign chatops start --token 123456:ABC-DEF...

# User sends /start 482913 to bind
```

**Available commands:**

| Command | Description | Mutating |
|---------|-------------|----------|
| `/help` | List available commands | No |
| `/start <code>` | Bind the Telegram chat to a user | No |
| `/status` | Fleet status | No |
| `/apps` | List the apps | No |
| `/doctor` | Health checks | No |
| `/secret list <app>` | List secret **keys** (never values) | No |
| `/deploy <app>` | Deploy | Yes |
| `/rollback <app>` | Roll back | Yes |
| `/backup <app>` | Back up | Yes |
| `/app restart <app>` | Re-deploy the current image | Yes |
| `/service status <kind>` | Report a system service's status | Yes |
| `/service restart <kind>` | Restart a system service | Yes |
| `/service install <kind>` | Install a system service | Yes |
| `/phpmyadmin link <app>` | Write the per-user phpMyAdmin vhost | Yes |
| `/le issue <domain>` | Issue a Let's Encrypt certificate | Yes |
| `/deployments <app>` | Recent deployments | No |
| `/watch <app>` | Monitor app | No |
| `/unwatch` | Stop monitoring | No |
| `/audit` | Recent audit events | No |

Natural language works too: "restart myapp", "service status nginx",
"link phpmyadmin for shop", "issue a certificate for example.com".

**Features:**
- Confirmation keyboards for every mutating command
- Natural language intents ("deploy myapp", "rollback api")
- **Per-user** rate limiting: 10 mutating commands per hour, persisted
  (the counter survives a restart, and one user with two bound phones
  shares one budget)
- RBAC enforcement — a Readonly user is refused
- Audit logging for every action

> A mutating command is only ever executed when a *pending
> confirmation* exists for it. The pending state is the proof that
> the operator was shown an "Approve / Cancel" prompt; the callback
> data alone authorises nothing.

---

## User Management & RBAC

```bash
# Add first user (becomes Owner)
sovereign user add alice@example.com --password --role admin

# Add viewer
sovereign user add bob@example.com --role viewer

# List users
sovereign user list

# Create API token
sovereign token create mytoken --scopes "app.deploy,secret.read" --ttl 30d
```

**Roles:**
- **Owner** — Full access (first user auto-assigned)
- **Admin** — Manage users, deploy, rollback
- **Developer** — Deploy, rollback, secrets
- **Readonly** — View only

---

## Self-Update

```bash
# Check for updates
sovereign update check

# Apply update
sovereign update apply

# Rollback
sovereign update rollback

# History
sovereign update history
```

**How it works:**
1. Downloads from `https://releases.sovereignruntime.dev`
2. SHA-256 verification
3. Atomic binary swap
4. Previous binary kept for rollback

---

## Diagnostics

```bash
# Basic checks
sovereign doctor

# Detailed
sovereign doctor --explain

# Auto-fix
sovereign doctor --fix

# Report
sovereign doctor --report /var/log/sovereign/doctor.md
```

**Check categories** (3 checks each, 21 in the basic level):
- System — kernel, memory, disk
- Binary — version, path, install location
- Storage — DB openable, writable, WAL mode
- Runtime — Docker socket, version, containers
- Proxy — Caddy installed, config valid, admin API reachable
- Secrets — master key exists, permissions, decrypts
- Network — **the system's TLS**: renewal timer, certificate expiry, DNS-01 credentials

`sovereign doctor --fix` runs the auto-fixes the failing checks offer
(`sqlite_enable_wal`, `master_key_repair_perms`) and **re-runs the
checks afterwards**, so the summary and the exit code describe the host
*after* the fix. A destructive fix is never applied automatically.

---

## Development

For prerequisites, building from source, running tests with `nextest`, local dev loops (`sovereign dev`), and contributor invariants, see [CONTRIBUTING.md](./CONTRIBUTING.md).

---

## Configuration

Default config location: `/etc/sovereign/sovereign.toml`

```toml
[storage]
path = "/var/lib/sovereign/sovereign.db"

[proxy]
listen = "127.0.0.1:8443"

[secrets]
master_key_path = "/var/lib/sovereign/master.key"

[auth]
bootstrap_admin_email = "admin@example.com"
# oidc_issuer = "https://auth.example.com"
# oidc_client_id = "sovereign"
```

---

## The Invariants

1. **One operator, 5 years.** `sovereign doctor` is the on-call's first command.
2. **A product in 6 months.** Scope is the moat.
3. **Sovereign by construction.** EU-only defaults, no US sub-processors.
4. **The CLI is the product.** TUI is the daily-driver. Web UI is V2 opt-in.

---

## License

Apache 2.0, unmodified, irrevocable. The license will not change. The source is the contract. See [LICENSE](./LICENSE).


## Preview environments (P15)

P15 adds disposable PR/branch environments with a durable `preview.up` /
`preview.down` job lifecycle. The base app remains unchanged. Branch previews
require a configured Git source and OCI builder; the worker clones into a
private temporary checkout, verifies the requested commit, enforces the
configured build subpath, and stores a digest-qualified image reference.

Enable previews only after a verified parent wildcard (or exact suffix domain)
is attached to the base app:

```sh
sovereign preview enable --app web --domain-suffix previews.example.com --max-live 3 --ttl-hours 72
sovereign preview create --app web --branch feature/login
sovereign preview list --app web --json
sovereign preview destroy feature/login --app web
```

Configure GitHub to send `pull_request` events for `opened`, `reopened`,
`synchronize`, and `closed`, with `WEBHOOK_HMAC_SECRET` configured. These PR
events always require a valid `X-Hub-Signature-256` and non-empty
`X-GitHub-Delivery`. The inbox binds the delivery ID to the raw-body SHA-256;
a delivery ID reused for different bytes is rejected. Preview builds use the
configured repository and never forward its deploy key to a different repo.

`--with-secrets` on `preview create` is an explicit per-preview consent; it
does not mutate the base app policy. Webhook previews inherit the policy
setting. Every live preview must have a finite expiry, capacity is enforced
atomically, and teardown has precedence over later synchronize/build updates.
The reaper queues teardown for expired/over-cap previews and marks stuck
previews with an operator-visible failure record.



## Robustness (P19)

P19 adds typed error codes and RFC 9457 HTTP errors, echoed request IDs,
pre-migration SQLite snapshots, exact migration lint allowlists, per-route
admission, bounded request bodies and job queues, disk-pressure pause/readiness,
and compile-out fault injection. Deploy recovery adopts only an exact
Sovereign-owned container whose image and lifecycle state are verified.

P19 is **not G5 production accepted**. The checked-in P19 plan records the
actual migration head (0062) and exact historical exceptions. The shared typed
CLI exit mapping is wired into the job CLI error boundary; some legacy command
handlers still classify errors through their existing paths. The Rust build,
full workspace tests, Clippy, live HTTP pressure tests, and the daemon
kill/restart crash matrix still need to pass on a qualified host. Use
`scripts/verify-runtime-p19-static.py` for source-contract checks only; it is
not a runtime qualification substitute.

## Disaster recovery (P18)

Sovereign supports encrypted whole-host `.sovdr` bundles. Export snapshots the
SQLite state and can include the portable master identity, daemon config, backup
sink snapshots and declared app volumes. Import is restricted to a fresh target,
verifies the bundle and database before publication, re-wraps the master key
under the target-local passphrase, and does not automatically resume imported
jobs. Review the [Disaster Recovery Runbook](./docs/disaster-recovery.md) before
using `sovereign dr export`, `sovereign dr inspect`, or `sovereign dr import`.
The two-host drill is `scripts/dr-drill.sh`; it requires disposable hosts and
manual confirmation that the source host has been destroyed. P18 is not
production-qualified until the Rust/runtime checks and a real cross-host drill
pass.


## Performance and scale (P20)

P20 adds deadline-aware deploy health probes, deploy-step histograms, immediate
engine/reconciler wakeups, cached digest pull avoidance, SQLite footprint
tuning, daemon RSS and database-size gauges, one-query route inventory, and
operator commands for database size/compaction and append-only audit reads and
JSONL exports. The default file-backed SQLite pool remains at one connection
until the eight-reader/one-writer contention gate is executed successfully.

Use `sovereign doctor`, `sovereign db size`, `sovereign audit list`, and
`sovereign audit export` for routine inspection. `sovereign db compact --yes`
is an offline maintenance operation; it refuses a live daemon or active jobs
and retains a rollback copy. See the [Performance and Scale Runbook](./docs/performance-runbook.md).

P20 static source checks and deterministic soak-budget fixtures pass. This is
not yet G5 production acceptance: Rust compilation/tests, real storage and
boot benchmarks, Docker warm-deploy qualification, and the detached 72-hour
disposable-host soak have not been executed in this environment. See
[`docs/plans/features/20-performance.md`](./docs/plans/features/20-performance.md).
"# CloudTool" 
