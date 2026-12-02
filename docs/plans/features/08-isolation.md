# 08 — Runtime isolation: limits, networks, ports, and the engine-agnostic runtime

**Features:** F9 (isolation).
**Test family:** T9 (real engine, not mocks).
**Gate:** G2.
**Depends on:** nothing structurally; benefits from doc 04's sandbox types.

---

## 1. Current state (verified)

**No isolation is applied at all.** Not "weak isolation" — none.

`crates/sovereign-runtime-docker/src/lib.rs:329-332`:

```rust
let host_config = HostConfig {
    port_bindings: Some(port_bindings),
    ..Default::default()
};
```

| Concern | State | Evidence |
|---|---|---|
| Memory / swap / CPU / pids / ulimits | **not set** — every `HostConfig` field is `Default` | `lib.rs:329-332` |
| `Privileged`, `ReadonlyRootfs`, `CapDrop`, `SecurityOpt` | **not set** | same |
| Per-app network | **none.** Every container joins Docker's default bridge | healthcheck resolves from `networks.get("bridge")`, `lib.rs:396-413` |
| Port binding | loopback only (`127.0.0.1`), ephemeral when blue-green | `lib.rs:162-169` |
| Port policy | a **denylist** at the proxy layer: `PLATFORM_RESERVED_PORTS = [2019,20190,2375,2376,7878,7879,8443]` | `ports/proxy.rs:22-50`; enforced at `reconcile.rs:141-149` |
| **V9** `ContainerSpec::mounts` | defined, **never consumed** by the adapter — a declared mount silently does nothing | `ports/runtime.rs:60-63` vs `lib.rs:338-344` |
| userns remapping | none anywhere in the workspace | — |
| Native unit resource directives | **none** — no `MemoryMax=`, `CPUQuota=`, `TasksMax=` | `systemd/src/native.rs:301-346` |
| Native hardening | actually decent: `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `CapabilityBoundingSet=`, kernel protections | `native.rs:328-337` |
| Podman | **not detected** | `ports/runtime.rs:109-128` (only `DOCKER_HOST`) |

The daemon's own unit does set `MemoryMax=512M`/`TasksMax=2048`
(`crates/sovereign/src/scripts/sovereign.service:18-19`) — which is exactly the
asymmetry: the control plane protects itself and the workloads are unbounded.

### Why this is a security item, not a polish item

Every app shares the default bridge. Any app can reach any other app's
ephemeral port on `127.0.0.1`, and — because Docker's default bridge NATs
outbound — a compromised app has full egress. The proxy's denylist does not
help: it prevents Sovereign from *routing* to a reserved port, not from an app
*binding* one.

---

## 2. Phase 08.1 — A typed runtime config, one shape, two adapters

**Change.** App isolation settings get a type that both the Docker and the native
adapter read. Today the shape is implicit in each adapter, which is how they
drift.

**Files**

- `new:` `crates/sovereign-core/src/domain/app_runtime_config.rs`

```rust
pub struct AppRuntimeConfig {
    pub cpu_quota: Option<CpuQuota>,      // e.g. 1.5 cores
    pub memory_max: Option<ByteSize>,     // hard cap
    pub pids_max: Option<u32>,
    pub network: NetworkPolicy,
    pub ports: PortPolicy,
    pub userns: UsernsMode,               // Host (default) | Remap
    pub read_only_root: bool,
    pub mounts: Vec<MountSpec>,
}

pub enum NetworkPolicy { Isolated, Egress { allow: Vec<EgressRule> } }
pub enum PortPolicy { None, Allowlist(Vec<u16>) }
```

- `new:` `crates/sovereign-storage-sqlite/migrations/0037_app_runtime_config.sql`

```sql
CREATE TABLE IF NOT EXISTS app_runtime_config (
    app_id          BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    cpu_quota       REAL CHECK (cpu_quota IS NULL OR cpu_quota > 0),
    memory_max      INTEGER CHECK (memory_max IS NULL OR memory_max >= 1048576),
    pids_max        INTEGER CHECK (pids_max IS NULL OR pids_max >= 1),
    network_policy  TEXT NOT NULL DEFAULT 'isolated' CHECK (network_policy IN ('isolated','egress')),
    egress_allow    TEXT,        -- JSON array of {cidr, port?}; NULL under 'isolated'
    port_policy     TEXT NOT NULL DEFAULT 'none' CHECK (port_policy IN ('none','allowlist')),
    port_allowlist  TEXT,        -- JSON array of ports; NULL under 'none'
    userns_mode     TEXT NOT NULL DEFAULT 'host' CHECK (userns_mode IN ('host','remap')),
    read_only_root  INTEGER NOT NULL DEFAULT 0 CHECK (read_only_root IN (0,1)),
    updated_at      INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS app_mount (
    id        BLOB PRIMARY KEY,
    app_id    BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    source    TEXT NOT NULL,      -- host path, validated to be under the app's data root
    target    TEXT NOT NULL,
    read_only INTEGER NOT NULL DEFAULT 0 CHECK (read_only IN (0,1)),
    UNIQUE(app_id, target)
);
```

- `modify:` `crates/sovereign/src/app_yaml.rs` — the `app.yaml` surface:
  `runtime: { cpu, memory, pids, network, ports, userns, read_only_root }` and
  `mounts: [{ source, target, read_only }]`. Validation is strict like the rest
  of the file (unknown keys rejected — `app_yaml.rs:694,708,719` already enforce
  this pattern).
- `modify:` `crates/sovereign-core/src/ports/storage.rs` +
  `storage-sqlite/src/app.rs` — persistence.
- `modify:` `crates/sovereign/src/commands_app.rs` — `sovereign app config
  set|show` for an app that is already deployed (a re-deploy is required, and
  the command says so).

**Defaults are secure.** `network_policy = 'isolated'`, `port_policy = 'none'`,
`userns = 'host'` (remap is opt-in because it breaks bind mounts on some hosts),
`read_only_root = 0` (many images write to `/tmp`; `PrivateTmp` covers systemd).
A **missing** config row means "isolated, no ports, no limits" — the *network*
default is safe even when the limits are absent.

**Exit criteria.** `app.yaml` round-trips every field; an unknown key is
rejected; a `mounts[].source` outside the app data root is rejected at
validation time, not at container-create time.

---

## 3. Phase 08.2 — The Docker adapter applies it

**Files**

- `modify:` `crates/sovereign-runtime-docker/src/lib.rs:329-344` — build the
  `HostConfig` from `AppRuntimeConfig`:

| Config | Docker |
|---|---|
| `memory_max` | `Memory`, `MemorySwap` **equal** (swap disabled) |
| `cpu_quota` | `NanoCpus` |
| `pids_max` | `PidsLimit` |
| `read_only_root` | `ReadonlyRootfs` + a tmpfs at `/tmp` |
| always | `CapDrop: ["ALL"]`, then the minimum set an app needs (`NET_BIND_SERVICE` only if it binds < 1024) |
| always | `SecurityOpt: ["no-new-privileges"]` |
| `userns = remap` | `UsernsMode: "host"` is the default; remap requests the daemon's remap mapping |
| `mounts` | **consume `ContainerSpec::mounts`** (**V9**) — bind mounts, `ro` when requested, source validated under the app data root |

- `new:` `crates/sovereign-runtime-docker/src/network.rs` — per-app network:
  - `create_app_network(app_id)` → a bridge network named
    `sov-<app-id-prefix>`, created at deploy, removed on app removal;
  - attach the container to it instead of the default bridge;
  - the proxy joins each app network (or, equivalently, the proxy reaches the
    app over a dedicated edge network) — one of the two, decided once and written
    down, because a container on an isolated network is unreachable by the proxy
    otherwise;
  - `isolated` with no egress: `Internal: true`;
  - `egress`: `Internal: false` plus the documented host firewall rules for the
    allowlist (Docker networks cannot express an egress allowlist on their own —
    the adapter writes nftables rules or refuses and says so; **it must not
    silently grant full egress**).
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs:396-413` — the healthcheck
  stops assuming `networks.get("bridge")`; it uses the app's network.
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — `ensure_upstream_port_allowed`
  gains a second gate: the **allowlist** from `PortPolicy`. The existing denylist
  (`proxy.rs:26-50`) stays as a backstop; an allowlist is what the product
  actually needs.

**Exit criteria (T9, real engine).**
- A container with `memory_max = 64 MiB` is OOM-killed at 64 MiB, not at the host
  limit.
- Two apps on different networks cannot reach each other's port.
- A port outside the allowlist cannot be published — refused at create time.
- A `read_only_root` container cannot write outside its mount and `/tmp`.

---

## 4. Phase 08.3 — The native unit applies it

**Files**

- `modify:` `crates/sovereign-systemd/src/native.rs:301-346` — render the
  resource directives:

| Config | systemd |
|---|---|
| `memory_max` | `MemoryMax=` and `MemorySwapMax=0` |
| `cpu_quota` | `CPUQuota=<percent>%` |
| `pids_max` | `TasksMax=` |
| `read_only_root` | `ProtectSystem=strict` (already) + `ReadWritePaths=` limited to the declared mounts |
| `network = isolated` | `PrivateNetwork=yes` (+ `IPAddressAllow`/`IPAddressDeny` when the host supports it) |
| `ports` | not applicable — a native process binds directly; the **allowlist is enforced at the proxy**, and the doc says so rather than pretending a unit can refuse a `bind()` |

- `modify:` `crates/sovereign-systemd/src/native.rs:304` — the unused `_port`
  parameter is either used (to health-check the unit) or removed. An unused
  parameter that looks like a feature is how the native path drifted from the
  container path in the first place.
- `modify:` `crates/sovereign/src/native_runtime.rs` — thread the config through.

**Exit criteria.** A native unit with `memory_max = 64M` is killed by systemd at
64M; `systemctl show -p MemoryMax` reports the configured value; a unit with
`PrivateNetwork=yes` cannot reach the internet.

---

## 5. Phase 08.4 — Engine-agnostic runtime (one detection, two adapters)

**Change.** Isolation is worthless if it only exists for one engine; D3 already
committed the product to Docker **or** Podman **or** another OCI engine.

**Files**

- `modify:` `crates/sovereign-core/src/ports/runtime.rs:109-128` —
  `RuntimeEndpoint::from_env` probes, in order:
  - `SOVEREIGN_CONTAINER_ENGINE` (explicit override)
  - `DOCKER_HOST` (existing)
  - `CONTAINER_HOST` (Podman's convention)
  - rootless Podman: `unix:///run/user/<uid>/podman/podman.sock`
  - rootful Podman: `unix:///run/podman/podman.sock`
  - `/var/run/docker.sock`
- `new:` `crates/sovereign-runtime-podman/` — an adapter that reuses the OCI
  wire protocol but differs where Podman genuinely differs: rootless port
  publishing (ports < 1024 need `net.ipv4.ip_unprivileged_port_start`), cgroup v2
  resource knobs, and the absence of a Docker-style `userns-remap` daemon flag.
- `modify:` `crates/sovereign/src/commands_daemon.rs` — the composition root
  selects the adapter from the probe, and logs the choice with its version.
  Every hard-wired `DockerRuntime::connect_from_env()` call site
  (`commands_deploy.rs:135`, `commands_logs.rs:73`, `commands_rollback.rs:89`,
  `commands_daemon.rs:147`, `webhook.rs:719`, `chatops_host.rs:215`) is replaced
  by the injected port.

**Exit criteria.** The whole T9 matrix runs against **both** adapters (parametrised
by a test fixture that starts the available engine); a host with only Podman
installed deploys and rolls back an app end to end.

---

## 6. What this document deliberately does not do

- Seccomp profiles beyond Docker's default. A custom profile is a separate,
  image-aware piece of work.
- Kata/gVisor sandboxes. The `RuntimePort` shape allows one; it is not built.
- Limiting the **build** sandbox here — that is doc 04 §3.
- Rootless Docker/Podman for the daemon itself. That is a packaging change with
  its own design doc.
