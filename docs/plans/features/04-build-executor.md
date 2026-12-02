# 04 — Build executor: an engine-agnostic, sandboxed on-host build

**Features:** the `build` half of auto-pull (D2), a new capability.
**Test family:** part of T9 (isolation) and T6 (deploy-as-job).
**Gate:** G2.
**Depends on:** doc 01 (the deploy job), doc 02 (git source).

**Operator decision D3:** the sandbox must **not** be hard-wired to Docker.
Docker, rootless Podman, or another OCI builder — selected by detection, with an
explicit override.

---

## 1. Current state (verified)

`deploy_mode: build` is a **lie the product currently tells**. It walks into a
branch that cannot build anything and records a failure:

`crates/sovereign/src/webhook.rs:768-789`:

```rust
let reason = "build dispatch has no executor in V0: image build \
              (RuntimePort::build_image) lands in V1.5";
queue_record_failure(state, app, &image_ref, reason);
```

which ends as a `DeploymentStatus::Failed` row with `image_ref = "build:<repo>"`.

| Thing | State | Evidence |
|---|---|---|
| `RuntimePort::build_image` | **does not exist anywhere**; the name appears only in that comment | — |
| Container engine detection | **Docker only** — `RuntimeEndpoint::from_env` reads `DOCKER_HOST`, else `/var/run/docker.sock` | `ports/runtime.rs:109-128` |
| Podman | **not detected.** The only `podman` string in Rust source is a comment | `ports/runtime.rs:2` |
| `ContainerSpec::mounts` | defined, **never consumed by the adapter** (**V9**) | `ports/runtime.rs:60-63` vs `runtime-docker/src/lib.rs:338-344` |
| Build logs | nothing to store them in | — |

The honest options were: retire `build`, or build it. D2 chose build it.

---

## 2. Design: three layers, one port

```
DeployHandler (doc 01)
      │
      ▼
BuildPort  (sovereign-core)      ← the only thing the core knows
      │
      ▼
sovereign-build  (new crate)     ← backend detection, sandbox policy, log capture
      │
      ├── CliDockerBuilder    docker buildx build / docker build
      ├── CliPodmanBuilder    podman build   (rootless preferred)
      ├── CliNerdctlBuilder   nerdctl build
      └── CliBuildahBuilder   buildah bud
```

**Why a CLI-driven builder rather than an API client.** The build needs the
engine's *builder* (BuildKit, or Buildah's equivalent), not the engine's
*daemon API*. Docker's BuildKit API is a gRPC surface with its own session
protocol; Podman exposes no equivalent. Driving the CLI is the only thing that
works identically across all four backends, and it keeps `sovereign-build`
free of a heavy protocol dependency. The CLI is invoked with an explicit argv,
never a shell string.

### 2.1 The port

**Files**

- `new:` `crates/sovereign-core/src/ports/build.rs`

```rust
pub struct BuildRequest {
    pub app_id: AppId,
    pub context_dir: PathBuf,        // already checked out by doc 02
    pub dockerfile: String,          // relative path inside the context
    pub build_args: BTreeMap<String, SecretRef>,  // refs, never values
    pub target: Option<String>,
    pub network: BuildNetwork,       // None | Registry | Open
    pub resources: BuildResources,   // cpu, memory, pids, disk
    pub labels: BTreeMap<String, String>,
}

pub struct BuildOutcome {
    pub digest: ImageDigest,   // sha256:…
    pub image_ref: String,     // what was tagged and pushed/loaded
    pub log_excerpt: String,   // bounded, redacted
    pub duration: Duration,
    pub cached_layers: u32,
}

#[async_trait]
pub trait BuildPort: Send + Sync {
    async fn probe(&self) -> Result<BuildEngineInfo, AppError>;   // kind, version, rootless
    async fn build(&self, req: &BuildRequest) -> Result<BuildOutcome, AppError>;
    async fn image_digest(&self, image_ref: &str) -> Result<Option<ImageDigest>, AppError>;
}
```

`BuildEngineInfo { kind: Docker|Podman|Nerdctl|Buildah, version: String, rootless: bool, supports_buildkit: bool }`.

`network` is an enum, not a bool, because "no network" breaks a normal
`npm install` and "full network" breaks the isolation story. The three values
are documented in §4.

### 2.2 The crate

**Files**

- `new:` `crates/sovereign-build/Cargo.toml`
- `new:` `crates/sovereign-build/src/lib.rs` — `detect()` and `BuildEngine`
- `new:` `crates/sovereign-build/src/detect.rs` — backend selection
- `new:` `crates/sovereign-build/src/cli.rs` — argv construction (pure, testable)
- `new:` `crates/sovereign-build/src/sandbox.rs` — resource caps, network policy,
  workspace lifecycle
- `new:` `crates/sovereign-build/src/logs.rs` — bounded capture + redaction hook
- `modify:` workspace `Cargo.toml` — `members`
- `modify:` `crates/sovereign/Cargo.toml` — dependency
- `modify:` `crates/sovereign/src/commands_daemon.rs` — construct the builder in
  the composition root, beside the runtime

### 2.3 Detection order

**Files**

- `new:` `crates/sovereign-build/src/detect.rs`

1. `SOVEREIGN_BUILD_ENGINE` env (or config) — explicit override, `docker|podman|nerdctl|buildah`.
2. `SOURI_…`-style host preference is **not** invented; the next rule is probe order.
3. Probe in order — `podman`, `docker`, `nerdctl`, `buildah` — using
   `<engine> info --format json` / `version` with a 5 s timeout.
4. Prefer **rootless** when both are present: rootless Podman, then rootless
   Docker (`docker context ls` for a rootless context), then rootful.
5. If none responds, `BuildPort` is **absent** — `deploy_mode: build` then fails
   with a clear "no build engine available; configure `SOVEREIGN_BUILD_ENGINE`
   or use `deploy_mode: pull`", not with a mysterious container error.

The chosen engine and its capabilities are recorded in every `build_record` row,
so "which engine built this image?" is answerable after the fact.

---

## 3. Phase 04.1 — The sandbox

**Change.** A build is a hostile workload: it runs arbitrary code from a
repository the operator may not control. It gets its own isolation profile, not
the app's.

**Files**

- `new:` `crates/sovereign-build/src/sandbox.rs`

Per-build guarantees:

| Concern | Rule |
|---|---|
| Workspace | a fresh `tempdir` per build, removed on success **and** failure; `git_source.subpath` bounds the context |
| User | rootless engine preferred; under a rootful engine, the build runs with `--security-opt no-new-privileges` and `--cap-drop ALL` |
| Resources | `--memory`, `--memory-swap` equal (no swap), `--cpus`, `--pids-limit`, and a bounded workspace disk quota checked before the build starts |
| Host mounts | **none.** The context is copied into the sandbox, not bind-mounted from `/` |
| Docker socket | never mounted into the build container |
| Secrets | build args that hold secrets arrive as `SecretRef`, are resolved at the last moment, and are passed via BuildKit secret mounts where available; otherwise they are written to a `--secret` file inside the ephemeral workspace and zeroized on drop |
| Timeout | a hard wall-clock cap (`BUILD_TIMEOUT`, default 30 min); expiry kills the engine process group and marks the job `retryable` |
| Logs | stdout+stderr captured to a bounded ring (default 8 MiB), redacted (§3.2), stored by reference |

### 3.1 Network policy

| Value | Behaviour | When to choose |
|---|---|---|
| `none` | `--network=none` | a hermetic build with vendored dependencies |
| `registry` *(default)* | the build runs on a dedicated network whose only egress is a configured allowlisted proxy (registries, package mirrors) | normal builds |
| `open` | full egress | explicitly opted in per app, **recorded in the build row** |

`registry` needs an egress proxy. If none is configured, the sandbox does **not**
silently fall back to `open`: it refuses the build with an actionable error, and
the app may opt into `open` explicitly. A security property that degrades
silently is not a security property.

### 3.2 Log redaction

`logs.rs` runs every captured line through the same redactor doc 05 builds for
the outbox (`sovereign-core/src/redact.rs`, one implementation, two callers).
A `LEAST_PRIVILEGE` build log that echoes a token must not become the place the
token is stored.

**Exit criteria (T9 subset).** A build that writes `MEMORY_MAX + 1` bytes is
killed by the memory cap, not by the OOM killer taking the daemon with it; a
build that tries to reach an arbitrary host under `network = registry` fails
with a connection error, not a timeout; the workspace directory does not exist
after either a success or a failure.

---

## 4. Phase 04.2 — The build job

**Change.** A build is a job, checkpointed like a deploy.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0031_build_record.sql`

```sql
CREATE TABLE IF NOT EXISTS build_record (
    id             BLOB PRIMARY KEY,
    app_id         BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    job_id         BLOB REFERENCES job(id) ON DELETE SET NULL,
    commit_sha     TEXT NOT NULL,
    repo_url       TEXT NOT NULL,
    subpath        TEXT,
    dockerfile     TEXT NOT NULL,
    engine_kind    TEXT NOT NULL CHECK (engine_kind IN ('docker','podman','nerdctl','buildah')),
    engine_version TEXT NOT NULL,
    rootless       INTEGER NOT NULL CHECK (rootless IN (0,1)),
    network_policy TEXT NOT NULL CHECK (network_policy IN ('none','registry','open')),
    image_digest   TEXT,
    state          TEXT NOT NULL CHECK (state IN ('running','succeeded','failed','cancelled')),
    error          TEXT,
    log_ref        TEXT,               -- path or blob id for the bounded capture
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_build_record_app ON build_record(app_id, started_at DESC);
```

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `BuildHandler`
  (`job_kind::BUILD = "build"`). Steps: `checked_out` → `built` → `pushed`.
  `inspect` asks the engine whether an image with the recorded digest exists —
  that is the observation, and it is the only way to resolve an `ambiguous`
  outcome.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — register the kind **only
  when `BuildPort` probed successfully**, mirroring how `health.probe` is gated
  on `prober`.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — when
  `deploy_mode = build`, step `built` calls `BuildPort` and hands the resulting
  digest to the pull path. The build handler can also run standalone (a
  `sovereign build` request), and the deploy then consumes the existing digest.

**Sub-phases**

- **04.2.1** — build and load into the local engine; no push. Useful for a
  single-host install with no registry.
- **04.2.2** — build and push to a configured registry, then record the digest.
- **04.2.3** — failure classification: a Dockerfile syntax error → `permanent`;
  a registry timeout → `retryable`; a killed-timeout build → `retryable` with
  the timeout in the error text.

**Exit criteria.** A `deploy_mode: build` app deploys successfully from a repo
with a `Dockerfile`; the `build_record` row carries the engine, the digest and
the bounded log; killing the daemon mid-build leaves a `running` row that a
restart settles honestly (the image either exists — `succeeded` — or does not —
`retryable`).

---

## 5. Phase 04.3 — Build surface and the retirement of the lie

**Files**

- `new:` `crates/sovereign/src/commands_build.rs` — `sovereign build list`,
  `sovereign build logs <id> [--follow]`
- `modify:` `crates/sovereign/src/cli.rs` — `Cmd::Build { cmd }`
- `modify:` `crates/sovereign/src/webhook.rs` — `dispatch_build` no longer
  records a failure. It enqueues a `deploy` job whose params carry
  `"mode": "build"`, exactly as the pull path does.
- `modify:` `crates/sovereign/llms.txt`, `README.md` — the `build` mode section
  stops describing a future feature and describes this one.
- `delete:` the "no executor in V0" string from `webhook.rs` and the
  corresponding README/CHANGELOG caveats.

**Exit criteria.** No code path records a `Failed` deployment for a build it did
not attempt. `README.md`'s deploy-mode table matches behaviour, and the
doc-drift test (§13) enforces it.

---

## 6. What this document deliberately does not do

- A shared build cache. v1 is per-app, opt-in, and off by default; a shared
  cache is a cross-tenant read path and needs its own threat model.
- Remote/off-host builders. The port is shaped so a `RemoteBuilder` can be
  added without changing the core, but it is not in scope.
- Multi-arch builds. `--platform` is a field on the request; the manifest-list
  handling is out of scope.
- Reproducible builds / provenance attestation. Deferred (README §11).
