# Sovereign native runtime implementation log

This log records changes actually applied to the current Sovereign working tree.
It is deliberately separate from the proposed master architecture plan.

## Slice 1 — P00 source baseline and P01 fail-closed build/runtime controls

### Implemented in this slice

1. Added `scripts/runtime-source-audit.py` and `docs/runtime/source-provenance.json` to identify exact Cloud/Kiri ZIP snapshots by SHA-256 and produce static source inventories without extracting untrusted archives.
2. Added `docs/runtime/source-provenance.md` describing product ownership boundaries, archive identity, licensing checks and the unverified build/test baseline.
3. Added SHA-256 OCI digest parsing to `sovereign-core::ports::build::ImageDigest`. Repository-qualified `repo@sha256:...` values are normalized to digest-only form; tags, empty values, wrong algorithms and malformed/truncated encodings are rejected.
4. Removed the synthetic UUID-shaped digest fallback from `OciBuildEngine::build`. A successful build that cannot provide a verifiable immutable digest now fails rather than recording a fabricated release identity. SQLite writes now validate/canonicalize digest values, and reads reject malformed persisted digest data instead of trusting old strings.
5. Hardened `EphemeralWorkspace`: exclusive private directory creation (0700 on Unix), bounded source entries/bytes/depth, no-follow file opens on Unix, single-link regular-file checks, identity checks between metadata and opened file, symlink preservation only for relative targets that remain within the context, rejection of escaping symlinks and special files, and stripping of setuid/setgid/sticky bits from copied filesystem permissions.
6. Changed the Docker adapter to reject an explicit `UsernsMode::Remap` request it cannot verify, instead of silently leaving daemon defaults in place. Explicit host mode is still supported for compatibility; it is not presented as a hardened tenant isolation mode.
7. Changed the CLI builder's `BuildNetwork::Registry` mode to fail closed. The old implementation mapped an allowlisted registry-only policy to `--network=host`, which violated the policy's stated semantics and exposed the host network. The isolated egress proxy/network contract remains to be implemented by the native build worker.
8. Made the legacy CLI builder reject requested per-build disk quotas because the adapter did not enforce `BuildResources::disk_quota_bytes`. Invalid memory, CPU and PID limits are also rejected before staging or spawning a builder.

### Tests added (not executed in this environment)

- Canonical SHA-256 digest parse and rejection of surrounding whitespace.
- Repository-qualified digest normalization.
- Rejection of tags, empty/truncated values, wrong algorithms and uppercase hex.
- Build registry-only policy cannot fall back to host networking.
- Legacy CLI builder rejects unimplemented per-build disk quotas and invalid memory, CPU and PID resource values.
- SQLite build-record updates reject malformed digest input without changing the stored record.
- Private build context copies ordinary files and preserves internal relative symlinks.
- Escaping symlink rejection.
- Hard-link rejection.
- Source root symlink rejection.
- Docker user-namespace remap request fails explicitly; host mode is explicit.

### Verification status

- Python source audit script: executed successfully on the two uploaded archives.
- TOML parsing: `Cargo.toml` and `crates/sovereign-build/Cargo.toml` parsed successfully with Python `tomllib`.
- JSON manifest: generated and parsed successfully.
- Rust formatting, compilation, unit tests, Clippy and runtime integration: **not run** because `rustc`, `cargo` and `rustfmt` are not installed in this environment.

### Known limitations still open

- The build context walker still uses path-based directory traversal. It preserves only lexically in-root relative symlinks and opens final regular files with `O_NOFOLLOW`, but a complete defence against hostile concurrent directory replacement requires descriptor-relative traversal (`openat2` with `RESOLVE_BENEATH`/`RESOLVE_NO_SYMLINKS` on Linux, with a carefully designed portable equivalent).
- The current builder has no native OCI output path that guarantees a manifest/index digest for locally built images. It now fails safely when the legacy engine cannot provide one. The native BuildKit integration must export/resolve an OCI artifact and verify every descriptor before producing `BuildOutcome`.
- The legacy CLI builder cannot enforce per-build disk quotas or registry-only network egress. Requests carrying these requirements are rejected before workspace creation. The native build worker must supply enforceable filesystem quotas and an allowlisted egress proxy/network before accepting them.
- Registry-only build networking is intentionally unavailable in the legacy CLI adapter until a dedicated egress proxy/network is implemented. The native build worker must not inherit broker/control-plane credentials or host networking.
- `ImageDigest::new` remains for compatibility with trusted internal/test call sites. External writes and SQLite reads now use `ImageDigest::parse`. Existing databases containing historical malformed values (including synthetic UUID-shaped values from the old fallback) will fail the affected record read until an explicit, auditable data-repair migration is applied; do not silently reinterpret those values as real digests.
- Docker compatibility remains in the transitional adapter. The eventual native runtime must own execution directly and must not invoke Docker Engine under the hood.

## Next implementation slice

P02: add versioned native runtime contracts and a capability snapshot model in `sovereign-core`; P03: implement a read-only Linux host capability probe; P04: define and test subordinate UID/GID mapping policy before any Kiri-derived container launcher is enabled.

## Slice 2 — P02–P05 native runtime contract, host probe, userns primitives and broker boundary

### Implemented in this slice

#### P02 — Versioned runtime contract (`sovereign-runtime-api`)

1. Added a transport-neutral API crate with protocol version 1.0, request correlation IDs, bounded frame constants, absolute request deadlines and stable remote error categories.
2. Added strict typed request/response envelopes. Protocol v1 exposes only `Ping`, `GetBrokerInfo`, `GetHostCapabilities` and `ValidateUserNamespaceMap`. There is deliberately no arbitrary process, mount, network, path or syscall RPC.
3. Added a canonical `WorkloadSpec` contract for immutable OCI image pins, process argv, secret references, resource limits, isolation class, read-only rootfs, managed-volume mounts, managed networking, egress allowlists, published ports and restart policy.
4. Added portable validation: exact digest pinning, Linux image platform, bounded argv/environment, unique environment variables and mount targets, normalized absolute paths, reserved mount targets, cgroup limit bounds, non-host network modes, CIDR validation, mandatory userns remap/no-new-privileges/seccomp for host-kernel workloads, and no arbitrary host bind path in the API.
5. Secret values are not embedded in the wire contract. Workloads can reference immutable secret IDs/versions; actual secret delivery remains deferred to the later sealed-FD/credential channel.

#### P03 — Linux capability discovery (`sovereign-runtime-host`)

1. Added a read-only host inventory for kernel/architecture/effective IDs, namespace handles, syscall availability, OverlayFS and filesystem visibility, cgroup v2 controllers/delegation, effective Linux capabilities, seccomp mode, `NoNewPrivs`, active LSMs, userns sysctls and nftables tooling/`CAP_NET_ADMIN` evidence.
2. Added errno-aware syscall probes for `clone3`, `pidfd_open`, `openat2`, `mount_setattr` and Landlock. A syscall blocked by seccomp/LSM is reported as `Blocked`, not misreported as absent.
3. Added an isolated `clone3(CLONE_NEWUSER)` capability probe. The temporary child immediately `_exit`s and is reaped; the broker's own namespace is never changed. Existing `/proc/self/ns/user` presence is not treated as proof that creating a new namespace is permitted.
4. Capability reports include warnings when cgroup controllers, user namespace creation or host LSM confinement cannot be confirmed. The report is evidence, not an automatic admission grant.

#### P04 — UID/GID mapping primitives

1. Added strict `/etc/subuid` and `/etc/subgid` range parsing for a designated service account, with overflow, zero-length, malformed matching entry and overlap rejection.
2. Added mapping planning that accepts only already-reserved UID/GID extents. It intentionally does not select “the first free range”: allocation must be durable and concurrency-safe in Sovereign state before launch.
3. Added `UserNamespaceMapping` validation for non-empty, bounded, ordered and non-overlapping extents; namespace root must map to non-zero host UID/GID; `setgroups=deny` is mandatory.
4. Added a `TargetProcess` handle backed by a pidfd. Mapping application revalidates the pidfd identity immediately before procfs writes, preventing the ordinary PID-reuse race.
5. Mapping write order is explicit: `setgroups=deny`, `uid_map`, then `gid_map`. The helper never releases or starts the child; P06 must provide a child gate and kill/reap the child on any partial failure.

#### P05 — Privileged broker and client boundary

1. Added `sovereign-runtime-broker`, a Linux-only broker process, and `sovereign-runtime-client`, an unprivileged Unix-socket client.
2. The broker requires root, a non-root explicitly configured client UID, optional primary-GID pinning, a root-owned non-group/world-writable socket directory, restrictive socket permissions, Linux `SO_PEERCRED` authorization, a bounded four-byte length-prefixed JSON frame, a five-second read deadline and bounded concurrency.
3. The broker refuses symlink/non-socket replacement, rejects a live existing broker, and removes its socket only when the recorded device/inode still matches.
4. The client enforces request timeouts, the frame limit, protocol compatibility and response correlation IDs.
5. Added `connect_native_runtime_broker()` as an explicit control-plane handshake. The legacy Docker adapter remains the deploy default until P06–P11 provide complete runtime lifecycle coverage and parity evidence.

### Tests added (not executed in this environment)

- Wire protocol version compatibility, nil request ID, expired/far-future deadlines and envelope round-trip.
- Workload contract acceptance and rejection of mutable image tags/digest mismatch, host-userns downgrades, writable rootfs mismatch, path traversal, reserved mount targets, invalid CIDRs and duplicate environment variables.
- Namespace map acceptance/rejection for host-root aliases in every extent, UID/GID owner mismatch, overlap, zero-length extents and unordered extents.
- Host capability report shape and pure controller parsing.
- Subordinate ID parsing, sorting, malformed/overflow/zero/overlap rejection and reserved-range enforcement.
- Pidfd-backed mapping write path and invalid map rejection before procfs writes.
- Broker socket path rejection, inode-safe cleanup and restrictive socket permissions.
- Client timeout clamping.

### Verification status

- Workspace and crate TOML: parsed with Python `tomllib`.
- Cargo.lock: parsed as TOML and checked for the newly added local packages/dependencies.
- Source-level checks: run for workspace membership, declared dependency paths, forbidden TODO placeholders in the P02–P05 files, and frame-size/peer-credential enforcement.
- Rust formatting, compilation, unit tests, Clippy and live broker tests: **not run** because `rustc`, `cargo` and `rustfmt` are not installed in this environment. No Rust test is reported as passing.

### Deliberate limitations / next gates

- P05 broker does not launch or stop workloads. There is no `Run`, `Kill`, `Mount`, `SetNetwork`, arbitrary filesystem or command-execution RPC. This is intentional until P06 supplies a complete, recoverable process lifecycle.
- User namespace range reservation is not yet implemented in durable storage. `plan_user_namespace_mapping` accepts a pre-reserved range only; concurrent allocations must be serialized and persisted by a later broker/control-plane operation before any tenant launch.
- The Kiri-derived agent must remain single-threaded for `clone3` fork-like process creation. P06 must not call Kiri's launch routine from Sovereign's Tokio worker threads.
- P04 mapping application has not been connected to Kiri `clone3`. P06 must add `CLONE_NEWUSER`, pidfd acquisition and a synchronization gate before calling the map writer.
- The workload contract is not yet converted from `AppRuntimeConfig`; existing Cloud defaults (`userns=host`) must not be silently auto-upgraded or downgraded. A migration/admission policy and explicit operator-visible remediation are required.
- The broker does not yet own kernel side effects. P06 must add a narrow operation journal, request deduplication, crash inspection and authorization grants before enabling lifecycle RPCs.
- This slice is a protocol and security boundary, not proof of host escape resistance. User namespaces, seccomp, LSM, mount confinement and networking require real-kernel integration tests and adversarial review.

## Next implementation slice

P06: introduce the dedicated single-threaded native executor, `clone3(CLONE_NEWUSER | CLONE_PIDFD | CLONE_NEWPID | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWCGROUP)` child gate, pidfd-based supervision, UID/GID map application and fail-closed setup/teardown. Only after that passes live-kernel tests should P07 add OCI layer/rootfs assembly and P08–P10 add resource, filesystem and network enforcement.

## Slice 3 — P06 dedicated single-threaded process lifecycle agent

### Implemented

1. Added `sovereign-runtime-agent` as a separate Linux executable and library. The broker no longer needs to execute fork-like Kiri `clone3` operations from a Tokio worker.
2. Added inherited Unix-socket IPC using FD 198, strict 64 KiB frame bounds, protocol versioning, UUID correlation, peer-credential validation and bounded client-side socket timeouts.
3. The broker verifies the sibling agent executable and its directory are root-owned and not group/world writable before starting it.
4. Broker startup now requires confirmed initial-user-namespace execution, effective `CAP_SETUID` and `CAP_SETGID`, and a successful `CLONE_NEWUSER` capability probe. It starts the agent and runs a gated namespace lifecycle proof before opening the public broker socket.
5. The agent verifies it is single-threaded, creates a child with `clone3(CLONE_PIDFD)` plus new user/PID/mount/UTS/IPC/cgroup/network namespaces, verifies pidfd identity and distinct namespace inode handles, applies P04 mappings while the child is blocked, then releases the child.
6. The child branch is deliberately minimal: close/read/check identity/`_exit`. It does not allocate, log, format errors, touch Rust synchronization primitives or run destructors after the fork-like clone.
7. The parent polls the pidfd with a deadline, uses pidfd signalling for failure cleanup, falls back to numeric PID signalling only while the direct child is still unreaped, and reaps before returning.
8. Added an ignored live-kernel test for a disposable Linux VM. No workload execution RPC has been added.

### Tests added (not executed here)

- Wait-status decoding.
- Explicit single-threaded-executor precondition.
- Ignored live test covering gated clone3, all seven namespace types, UID/GID mapping before release, PID 1 and namespace-root identity, pidfd polling and reaping.

### Additional P03 hardening

- Added a non-mutating `pidfd_send_signal` syscall-presence probe used by the P06 cleanup path.
- The initial-user-namespace probe now treats `EPERM` under an active or unknown seccomp mode as inconclusive. A seccomp filter can synthesize `EPERM`; that must not be mistaken for proof of initial-user-namespace membership.

### Deliberate limitations

- The P06 map used by broker startup is disposable and maps namespace root to the configured unprivileged Sovereign control-plane UID/GID. It is only a runtime lifecycle proof, not a durable tenant subordinate-ID reservation.
- The P06 child does not mount a root filesystem, run an image command, set cgroup limits, configure a network interface, publish ports, or persist workload state.
- The agent inherits privileged broker credentials. The process split satisfies the single-threaded `clone3` execution constraint, but a later security phase must implement a real capability partition so the broker cannot mutate host runtime resources directly.
- `sovereign-runtime-agent` must be packaged beside the broker or explicitly configured with `--agent-path`.

### Verification status

- Static review performed for framing, agent identity, pidfd lifecycle, mapping-before-release ordering and fail-closed cleanup.
- Cargo manifests and lockfile require static parsing/consistency checks after the new crate integration.
- Rust formatting, compilation, unit tests, Clippy and the ignored live-kernel test remain unrun because the current environment has no `rustc`, `cargo` or `rustfmt` executable.

#### P06 follow-up hardening

1. Added protocol tests for envelope round-trip, unknown operation rejection and unknown-field rejection.
2. Added IPC framing tests proving zero-length and over-limit frames are rejected from the length header before allocating the body.
3. Bounded the agent's graceful-shutdown write to 100 ms before the SIGKILL/reap fallback; normal operation IPC retains its 15-second deadline.
4. Closed the parent gate before failure cleanup when the child has not been released, guaranteeing EOF-driven child exit even if host policy filters signal syscalls. pidfd polling now retries `EINTR` against a fixed deadline.
5. Added `scripts/verify-runtime-p06.sh` as the repeatable formatting, Clippy, unit-test and opt-in disposable-VM validation gate.

These tests and checks are added but not executed here because the Rust toolchain is unavailable in this environment.

## Slice 4 — P08 constrained mount namespace and storage lifecycle probe

### Implemented

1. Added strict `MountNamespacePlan` and `VolumeMountSpec` contracts with unknown-field rejection, bounded volume count, normalized absolute container destinations, reserved runtime mountpoint denial and nested/duplicate destination rejection.
2. Added descriptor-pinned preparation of the OCI-composed lower rootfs, per-workload upper/work/merged directories, the Sovereign volume root, named-volume sources and the minimal device allowlist. Host paths are opened component-by-component with `O_NOFOLLOW`; the rootfs path resolver's root-open operation was changed from `canonicalize()+open()` to pinned `openat()` traversal to remove the ancestor replacement race.
3. Named volume sources must be descendants of the configured volume root, on the same kernel mount ID as that root, owned by the workload's mapped container-root UID/GID at the source root, and not group/other writable. Data volumes are non-recursive bind mounts, always `nosuid,nodev,noexec`, optionally read-only.
4. Added a fresh mount namespace with recursive private propagation and an OverlayFS mount over exactly one OCI-composed immutable rootfs lower directory. The root mount is `nodev,nosuid`; read-only is applied when requested.
5. Added a read-only `proc` mount with `hidepid=2`, an empty read-only `/sys`, isolated `/dev`, bounded `/run`, `/tmp` and `/dev/shm` tmpfs mounts, and a private `devpts` instance. Every tmpfs has both byte and inode limits. Only `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random` and `/dev/urandom` are bind-mounted from the host.
6. Runtime-managed mountpoint directories in the workload upper layer are re-opened without following symlinks and normalized to mapped container-root ownership/mode before each probe. Volume mount destinations are checked as real directories but application metadata is preserved.
7. Added descriptor-based post-mount verification: the child checks filesystem magic and effective `statvfs` mount flags for OverlayFS, procfs, tmpfs, devpts, device binds and volume binds. A successful `mount(2)` return is not by itself considered a successful probe.
8. Mounts are recorded in reverse-teardown order. The probe uses normal `umount2` only; it does not use `MNT_DETACH`. A cleanup error fails the probe, the child is reaped, and kernel destruction of the disposable mount namespace is the final cleanup boundary.
9. Added ignored live-kernel test for a disposable Linux VM and unit tests for destination policy, symlink rejection, ownership mapping, volume-root permissions, mount-ID consistency and mount flag verification.

### Deliberate limitations

- P08 is still a disposable mount-namespace probe. It does not perform `pivot_root`, attach a cgroup, configure networking, inject runtime secrets, execute an application entrypoint, or keep a workload mount namespace alive across agent operations.
- The volume validation checks the source root's ownership/mode and same mount identity. It does not recursively inspect every descendant, reject every hardlink topology, or normalize a pre-existing tenant data tree. The volume provisioner must own that job before accepting untrusted tenant data.
- `/sys` is an empty read-only tmpfs, not a filtered sysfs. `/proc` is read-only; configurable namespace-safe sysctls are not yet implemented.
- Persistent mount records and crash reconciliation for long-lived workloads are not part of the short-lived probe. P08 evidence must not be misrepresented as workload-lifecycle recovery.
- Rootfs lower-tree offline tamper detection remains a P07 release gate; the completion marker is provenance metadata, not a Merkle digest of every extracted file.

### Verification status

- Updated shell validation script syntax and source-level static checks: run after this slice.
- Additional bind-mount verification compares the mounted tree's `(st_dev, st_ino)` to the already-open source descriptor; unit coverage accepts a duplicated descriptor for the same inode and rejects a different directory.
- Cleanup review confirmed a Linux API constraint: `umount2(2)` resolves a pathname and has no mount-FD unmount primitive. P08 uses the pinned original target through `/proc/self/fd`, normal (non-lazy) unmount, strict reverse order and a private, disposable namespace with no workload process. This is not sufficient by itself for an exposed long-lived workload namespace; admission must deny tenant mount authority until a stronger mount lifecycle is implemented.
- Added `scripts/verify-runtime-p08-static.py` as a repeatable toolchain-independent static gate. It passed all 18 P08 invariants, parsed all 33 Cargo manifests (including the existing UTF-8 BOM manifest), parsed all 611 Cargo.lock package records, and resolved all 63 local path dependencies.
- `scripts/verify-runtime-p08.sh` passed `bash -n`; `scripts/runtime-source-audit.py` passed Python bytecode compilation. These are static/syntax checks only.
- Cargo formatting, compilation, unit tests, Clippy and ignored live mount tests: not run because `cargo`, `rustc` and `rustfmt` are unavailable in this environment.
- This environment runs Linux 6.18.57 but lacks effective `CAP_SYS_ADMIN`; live mount tests are therefore not safe or possible here. The ignored test must run in a disposable Linux VM with the documented capabilities and backing filesystem.

### Next implementation slice

P09: cgroup v2 workload resource lifecycle—controller/delegation admission, `CLONE_INTO_CGROUP` where supported, memory/cpu/pids/io limits, pressure/OOM reporting, freeze/thaw, kill and cleanup semantics. P09 must remain a separate gated probe until P06–P08 can be exercised together on a disposable host.


## Slice 6 — P09 cgroup v2 resource and lifecycle foundation

### Implemented

1. Added `sovereign-runtime-cgroup` as a dedicated Linux cgroup v2 manager. It resolves only the current systemd service cgroup, verifies cgroup2 filesystem identity and root ownership, rejects non-domain hierarchies, and uses descriptor-relative `openat(O_NOFOLLOW)` operations.
2. Added a delegated topology with `control/` and `workloads/` siblings. The broker moves itself into `control/` before enabling `cpu`, `memory`, `pids` and optional `io` controllers. The workload subtree has a maximum depth of one and 4,096 descendants.
3. Added bounded resource policy for `memory.high`, `memory.max`, `memory.swap.max`, `memory.oom.group`, `cpu.max`, `cpu.weight`, `pids.max`, `io.weight` and trusted-device `io.max` rules. Non-default I/O policy is rejected if the `io` controller is not delegated. Applied controls are read back and compared before a process can enter the cgroup.
4. Added snapshots for memory usage/peak/events, CPU accounting/throttling, PID counters, I/O stats, PSI and population/freeze state. Optional PSI and kernel-version-specific counters are represented as absent.
5. Added freeze/thaw with `cgroup.events` readback, race-safe subtree kill through `cgroup.kill`, pidfd observation, direct-child reaping, and removal only after the kernel reports the cgroup unpopulated.
6. Added inherited cgroup FD 197 to the dedicated agent protocol (IPC remains FD 198). The agent verifies the descriptor is cgroup v2, root-owned, domain-typed, controller-enabled and has no unexpected members/descendants.
7. Added `CLONE_INTO_CGROUP` to the gated P09 child creation. The agent verifies `cgroup.procs` contains the child before mapping/release, exercises freezer transitions, creates a second gated child for `cgroup.kill`, reads final counters, and removes the probe cgroup.
8. Broker readiness now requires verified cgroup placement-before-release, OOM-group policy, freeze/thaw, cgroup.kill and cleanup results.
9. Distinguished `probe-<uuid>` from durable `workload-<uuid>` cgroups. Startup may prune only empty, valid probe cgroups left by interrupted qualification. An existing durable workload cgroup blocks startup and is never auto-deleted or silently adopted; Cloud-owned desired-state reconciliation is a P10 gate.
10. Added a dedicated systemd service template with `Delegate=cpu io memory pids`, a root-only broker boundary, `KillMode=control-group`, and a deliberately limited capability bounding set. This template is not yet installed by packaging.
11. Added P09 design/runbook, validation report, static verification script and Rust compiler/unit/Clippy/live-service validation entrypoint.

### Tests added (not executed here)

- cgroup v2 manager/controller configuration and applied control checks;
- I/O budget requires a trusted block-device resolution;
- non-default I/O weight fails closed without the I/O controller;
- cgroup domain type enforcement;
- safe probe cgroup pruning and refusal to delete `workload-*` cgroups;
- PID/cgroup parser and state tests;
- API bounds for memory, swap, CPU, PID and I/O policy;
- broker startup checks all kernel lifecycle proof fields.

### Deliberate limitations

- P09 is only a disposable broker-startup lifecycle probe. No application `Run` or `Exec` operation has been added.
- Long-lived workloads must not live under the broker service cgroup because `KillMode=control-group` terminates the service subtree. P10 must introduce a separate durable workload delegation boundary and recoverable desired/observed-state reconciliation before tenant applications are launched.
- A `workload-*` cgroup left by a crash blocks broker startup until the P10 reconciler exists. It is never auto-pruned. Only an empty `probe-*` cgroup is eligible for automatic cleanup.
- Per-volume block device resolution for `io.max`, workload scheduler integration, I/O policy, OOM remediation and durable resource accounting remain future work.
- The systemd unit template, broker/agent binary installation and environment file are not yet wired into the installer/package lifecycle.

### Verification status

- Added `scripts/verify-runtime-p09-static.py` and `scripts/verify-runtime-p09.sh`.
- Static checker results and shell/Python syntax checks are recorded in `P09-validation-report.md`.
- Rust formatting, compilation, unit tests, Clippy and live systemd/cgroup qualification are not run in this environment because `cargo`, `rustc` and `rustfmt` are unavailable. Live cgroup administration also requires a disposable Linux VM with the documented delegated controllers and permissions.

### Next implementation slice

P10: separate durable workload cgroup ownership from the broker service lifecycle; add Cloud-state-backed admission/reconciliation, workload identity and ID reservations, runtime journal correlation, restart recovery and systemd scopes/service units so broker upgrades do not kill application workloads. Do not add application launch until that boundary is proven.


### Slice 06 — P09 resource lifecycle

- Added a systemd-delegated cgroup v2 manager with a dedicated broker control leaf and sibling workload subtree.
- Added bounded memory, CPU, PID and optional block-device I/O policy with kernel readback, telemetry, freezer and cgroup.kill lifecycle.
- Added single-threaded agent qualification using clone3(CLONE_INTO_CGROUP), placement verification before gate release, pidfd supervision and strict cleanup.
- Startup cleanup prunes only empty `probe-*` cgroups; existing durable `workload-*` cgroups block startup until a Cloud-owned reconciler can inspect desired state.
- Added a systemd service template. Package/installer integration and persistent workload recovery are intentionally deferred to P10.
- Tightened manager-side admission parity: configured memory.high has a 1 MiB floor and CPU quota is capped at 1,000,000,000 microseconds per period.
- Static checks are repeatable; Rust compilation, unit tests, Clippy and live cgroup execution were not available in this environment.
- Added a permanent trust-boundary rule: writable cgroup directories and cgroup.freeze/cgroup.kill handles remain inside the privileged broker/agent; no tenant-facing API or plugin receives them.


### P09 hardening continuation — telemetry and teardown correctness

- Changed core `memory.events`, `pids.events`, `cpu.stat`, and `cgroup.events` parsing to require the expected keys, reject duplicate/malformed counters, and propagate parse failures instead of silently synthesizing zero values. Optional kernel-version-specific `oom_group_kill` and `io.stat` now preserve absence explicitly instead of collapsing unsupported data into zero/empty values.
- Changed optional PSI and `io.stat` parsing to propagate malformed-data errors; PSI records now require complete averages and totals, reject duplicate/unsupported fields, and validate finite percentages in the 0–100 range.
- Added full `cgroup.procs` parsing to membership proofs. Malformed or zero PIDs now fail the proof even when the requested PID appeared earlier in the file.
- Teardown/reuse now checks `nr_descendants` and, when exposed by the kernel, `nr_dying_descendants`, in addition to population and `cgroup.procs`.
- Freeze/thaw treats a transition to an unpopulated cgroup as complete because no task remains to freeze or thaw.
- Broker startup now checks required controllers and compares configured resource limits to the agent's kernel readback before binding the client socket. Fixed reuse of the non-`Copy` namespace mapping by cloning it for the first probe.
- Added unit coverage for missing/duplicate/malformed telemetry, incomplete PSI, malformed process membership and dying-descendant cleanup refusal. These Rust tests remain unexecuted until a pinned Rust toolchain is available.
- Static verification is toolchain-independent; it does not establish Rust compilation, Clippy cleanliness or live cgroup behavior.


## Slice 14 — P11.13–P11.20 durable remote deployment saga (2026-11-21)

- Added typed, canonical, secret-free remote deployment intent and an append-only SQLite saga event ledger. The initial event and saga row commit in one transaction; actual caller fence is persisted.
- Added generation/fence CAS, immutable image digest, canonical container identity, exact health evidence, and strict compensation evidence validation. SQLite independently rejects secret-bearing and path/mount-bearing specs.
- Connected the remote deploy job to persist deployment/saga intent and park in `needs_operator` before effects. No unsupported agent deploy command is emitted. Remote rollback remains fail-closed.
- Kept remote traffic promotion disabled because the current proxy contract is loopback-only. Added bounded stale-saga parking instead of unsafe blind replay.
- Added SQL and source-contract verification, sequential migration-chain validation, and a Linux two-host G3 matrix. Corrected a stale Rust phase-graph test that expected promotion despite the fail-closed production transition graph.
- Validation: 49 P09 invariants; 51 P10 invariants; 105 P11 fleet invariants; 24 P11 deployment-saga source contracts plus a negative dispatch check; P10/P11 SQLite checks and all 43 migrations passed. Python/shell syntax checks passed. Rust compile/test/Clippy and live G3 remain unverified because the toolchain and multi-host runtime are unavailable.


## Slice 19 — P11.23 Nginx authenticated remote-upstream candidate parity (2026-11-22)

- Added an engine-discriminated `RemoteRouteConfigFormat`; the Caddy remote candidate is tagged as `CaddyJsonV1` and Nginx as `NginxHttpSnippetV1`.
- Implemented a read-only Nginx mTLS candidate builder over the existing typed `RemoteUpstream` trust boundary. It validates host, descriptor and timeout, reads host/generation identity files using no-follow bounded opens, verifies the CA/client certificate fingerprints, enforces owner-only private key permissions and zeroizes key bytes after hashing.
- Added deterministic Nginx HTTPS upstream rendering with explicit TLS SNI/name verification, CA validation, mTLS client credentials, TLS 1.2/1.3 and bounded proxy timeouts. Rejects unsafe identity paths rather than interpolating or attempting ad-hoc Nginx escaping.
- Added tests for candidate construction without changing live config, key rotation digest binding, symlink/mode/fingerprint rejection, TLS directive completeness and path injection.
- Deliberately did not add remote activation, Nginx reload, active-config readback, saga promotion, remote deploy/rollback, or compensation. Candidate generation is not a receipt.
- Rust toolchain is unavailable in the current environment, so Cargo formatting/check/test/Clippy are unverified. The P11.23 remote-upstream verifier passes 73 source contracts, Nginx proxy-ownership verification passes 35 contracts, and the toolchain-independent P11 static/SQLite stages pass including all 43 migrations. A representative snippet with the emitted Nginx directives and temporary valid CA/client credentials passed Nginx 1.26.3 `-t`; because the Rust binary could not be compiled, this does not verify the exact Rust-rendered bytes. TLS handshake, live activation, and G3 validation remain pending.


## Slice 20 — P11.24 identity-bound runtime observation (2026-11-22)

- Added a runtime observation record that binds container ID, canonical name, configured image, state, restart count, published ports and runtime labels.
- Added an explicit optional exact-name inspection operation; only a runtime 404 maps to absence. Other failures remain unknown/errors.
- Added control-plane-owned container labels to `ContainerSpec` and wired them into Docker container creation. Runtime inspection preserves every daemon-reported host IP/port binding and never assumes an empty host IP means loopback.
- Added the P11 end-to-end completion program and hard acceptance definition.
- Rust toolchain unavailable; compile/test/format/Clippy not qualified. No runtime daemon or G3 integration executed.
