# P09 — cgroup v2 resource and lifecycle foundation

## Status and boundary

P09 adds a privileged, Linux-only cgroup v2 manager and a disposable broker-startup qualification operation. It is **not** a production application workload launcher. The only agent operation using this manager is `ProbeCgroupLifecycle`; there is no public `Run`, `Exec`, arbitrary cgroup-path, or user-supplied PID operation.

The Cloud/Sovereign control plane remains the authority for desired application state, tenant ownership, policy, job idempotency, leases, release records and recovery decisions. This crate owns the kernel resource controls for one delegated cgroup subtree. The agent receives a directory file descriptor, not an untrusted path.

## Cgroup delegation topology

The broker must run as root in its own systemd `.service` unit with `Delegate=cpu io memory pids`. The implementation resolves the current service cgroup from `/proc/self/cgroup` and `/proc/self/mountinfo`; it scans all visible cgroup2 mount views and selects one whose mount root contains the process membership path. It rejects missing/duplicate unified membership and non-normalized paths; it does not accept a path from the control plane.

The service cgroup is organized as:

```text
system.slice/sovereign-runtime-broker.service/   # systemd delegation boundary
├── control/                                      # broker + dedicated agent
└── workloads/                                    # runtime-owned cgroup parent
    ├── probe-<uuid>/                             # temporary P09 qualification only
    └── workload-<uuid>/                          # reserved for P10+ durable workloads
```

The broker moves itself into `control/` before enabling domain controllers on the service cgroup. The parent is then empty of direct processes, satisfying the cgroup v2 no-internal-process constraint for domain controllers. The broker enables available controllers top-down, creates `workloads/`, enables controllers for its child cgroups, and caps `workloads/` to depth 1 and 4,096 descendants. Both `cgroup.max.depth` and `cgroup.max.descendants` are read back and compared with the configured values before startup succeeds.

The child `control/` and `workloads/` directories must be root-owned, not writable by group/other, and remain domain cgroups. Threaded cgroups are rejected. The implementation never writes outside the service cgroup discovered for the running broker.

`Delegate=` makes a subtree available for manager-owned cgroup operations; the manager still checks controller availability and enables controllers in `cgroup.subtree_control`. See the [systemd cgroup delegation design](https://github.com/systemd/systemd/blob/main/docs/CGROUP_DELEGATION.md) and [kernel cgroup v2 documentation](https://docs.kernel.org/admin-guide/cgroup-v2.html).

## Broker/agent descriptor boundary

- FD 197: inherited `workloads/` cgroup directory descriptor.
- FD 198: private Unix stream IPC descriptor.
- The broker duplicates source descriptors above the reserved range, then `dup2`s them in `pre_exec` so aliasing cannot overwrite an existing descriptor.
- The agent verifies the IPC peer is its direct root-owned parent using `SO_PEERCRED` and adopts the cgroup descriptor only after `fstatfs` confirms cgroup v2.
- The agent validates the delegated parent is a root-owned domain cgroup, has the required controllers enabled, contains no direct tasks and has no visible or dying descendants. Membership checks parse every `cgroup.procs` entry and fail on malformed PID data rather than treating it as absence.
- The agent does not accept a cgroup pathname or numeric PID in the protocol.

### Delegated control-file authority

`cgroup.freeze` and `cgroup.kill` are privileged control knobs, not ordinary process signals. The kernel applies them to every process in the cgroup subtree, including descendants, without checking the writer's ordinary signal permission. Passing an open descriptor to either file therefore grants the recipient freeze/kill authority over whatever later enters that subtree. Writable cgroup directory handles and these control-file descriptors must remain exclusively inside the trusted broker/agent boundary. They must never be returned to the control plane, tenant process, plugin, MCP tool, or workload. Tenant-facing operations must be typed broker requests independently authorized and scoped to one workload identity.

The dedicated agent remains single-threaded because its fork-like `clone3` child path performs only tightly bounded syscalls before `_exit`. The broker's Tokio runtime is configured as current-thread and does not perform the fork-like operation itself.

## Workload v1 resource contract

The runtime rejects unbounded or invalid v1 settings before creating a cgroup:

| Control | v1 admission policy |
|---|---|
| `memory.max` | Required; 1 MiB through 2^60 bytes |
| `memory.high` | Optional; must not exceed `memory.max` |
| `memory.swap.max` | Required and bounded; default is zero |
| `memory.oom.group` | Must be set to `1` and read back as `1` |
| `cpu.max` | Required finite quota; period 1,000–1,000,000 µs |
| `cpu.weight` | 1–10,000 |
| `pids.max` | Required; 1–1,000,000 |
| `io.weight` | 1–10,000 when `io` is available; non-default weight is rejected if `io` is unavailable |
| `io.max` | Optional; requires `io` controller and trusted resolved block-device identities |

I/O device major/minor values must be resolved by trusted runtime code from actual workload storage/mount topology. They are not accepted from a tenant's workload JSON. The current P09 startup probe requests no I/O budget. OverlayFS/volume-to-block-device resolution and per-volume policy are not implemented yet.

After applying limits, the manager reads the controls back from the kernel and compares them with the requested policy. A successful write without matching readback is a failed admission. I/O budget readback checks each configured `rbps`, `wbps`, `riops` and `wiops` value for each trusted device.

## Atomic placement and gated process lifecycle

The agent creates the temporary probe child using:

- `CLONE_PIDFD` to acquire a pidfd at creation;
- `CLONE_INTO_CGROUP` with the already configured cgroup directory FD;
- fresh user, PID, mount, UTS, IPC, cgroup and network namespaces;
- a one-byte Unix-socket gate.

The order is deliberate:

1. Validate the user namespace mapping and single-threaded invariant.
2. Create `probe-<uuid>` and apply all cgroup limits.
3. Read back limits, including `memory.oom.group`.
4. Call `clone3` with the cgroup FD in `clone_args.cgroup`.
5. Verify pidfd identity, distinct namespace handles, and that `cgroup.procs` already contains the host PID before the child is released.
6. Freeze the gated child and observe `cgroup.events: frozen 1`; thaw and observe `frozen 0`.
7. Apply UID/GID mappings while the child is still gated.
8. Release the child; wait through its pidfd and reap the direct child.
9. Create a second gated process directly inside the same cgroup, issue `cgroup.kill`, wait for `populated 0`, verify SIGKILL and reap it.
10. Read final counters, verify the subtree is empty, and remove the temporary cgroup.

This avoids the transient accounting gap of creating a process in the broker's cgroup and moving it later. `CLONE_INTO_CGROUP` is available for cgroup v2 from Linux 5.7; it requires a cgroup directory FD and remains subject to the normal cgroup placement rules. See [`clone(2)`](https://man7.org/linux/man-pages/man2/clone.2.html).

## Resource telemetry

`CgroupSnapshot` reads kernel state rather than estimating from host process lists:

- memory current/max/peak when available;
- memory low/high/max/OOM/OOM-kill/group-OOM event counters;
- CPU usage/user/system and CFS throttling counters;
- PID current/max and `pids.events`;
- per-device `io.stat` read/write bytes and operations;
- CPU, memory and I/O PSI averages where supported;
- `cgroup.events` populated/frozen state.

The parser contract is deliberately fail-closed. Missing required CPU, memory, PID or population counters, duplicate keys, invalid numbers, incomplete PSI records, and malformed available I/O/PSI files return an error; they are never converted into a plausible zero-usage reading. `memory.peak`, `memory.events:oom_group_kill`, PSI files, and `io.stat` remain optional where the kernel/interface does not expose them; their public snapshot fields preserve absence as `None` rather than reporting a fabricated zero/empty reading. Unsupported PSI fields are rejected rather than silently ignored. Pressure data is an input to future scheduling and alerting, not an automatic remediation decision in this slice.

## Freeze, kill and removal semantics

- Freeze and thaw write `cgroup.freeze` and wait for the kernel's `cgroup.events` state transition. Timeouts are errors. If the cgroup becomes unpopulated during a transition, the operation completes because no task remains whose freezer state can violate the request.
- Termination uses `cgroup.kill`, which kills processes in the cgroup subtree and handles concurrent forks/migrations. There is deliberately no PID-list enumeration fallback.
- Removal requires `cgroup.events populated 0`, an empty `cgroup.procs`, and both `cgroup.stat` counters (`nr_descendants` and `nr_dying_descendants`) to be present, valid and zero; missing or malformed dying-descendant evidence is an error, never an assumed zero. `unlinkat(AT_REMOVEDIR)` remains the final kernel-enforced removal operation.
- Rust handle destruction does not implicitly kill a workload. Explicit lifecycle methods own destructive effects.
- Failure paths after child creation attempt cgroup subtree kill, then pidfd-targeted termination as a fallback, and always attempt to reap the direct child.

The kernel documents `cgroup.kill` as a write-only `1` operation that sends SIGKILL to all processes in the cgroup and descendants while handling concurrent forks. See [cgroup v2 interfaces](https://docs.kernel.org/admin-guide/cgroup-v2.html).

## Startup crash policy and durable workload distinction

P09 creates temporary `probe-<uuid>` cgroups only. On broker startup, the manager may prune an **empty**, correctly named `probe-*` cgroup left by an interrupted startup qualification. It never kills a populated probe cgroup.

A `workload-<uuid>` cgroup is treated differently. If one exists when the broker initializes its delegated subtree, startup refuses rather than deleting it or assuming it is safe to adopt. This protects durable Cloud state and telemetry from an indiscriminate cleanup routine. P09 intentionally exposes no API for reopening a persistent workload cgroup. P10 must add that capability together with an authoritative workload record, lease/generation fencing, expected resource policy, and kernel readback checks; a UUID-derived name alone is not authority to adopt a cgroup.

This means P09 does not support persisted applications across broker restarts. P10 must first design the stable workload delegation boundary and state reconciliation. In particular, the current broker service's `KillMode=control-group` means stopping that service kills every process in its service cgroup tree. Durable application processes must not be hosted as children of the broker service cgroup. P10 should move long-lived workload cgroups into a separately managed workload service/scope or equivalent systemd-owned lifecycle boundary before application launch is enabled.

## Systemd unit template

The source includes `crates/sovereign/src/scripts/sovereign-runtime-broker.service`. It is a template only; the current installer/package flow does not yet install the broker/agent binaries, this unit, or `/etc/sovereign/runtime-broker.env`.

The environment file must define:

```ini
SOVEREIGN_CLIENT_UID=<numeric non-root control-plane uid>
SOVEREIGN_CLIENT_GID=<numeric group id; optional>
```

The template uses `Delegate=cpu io memory pids`, `KillMode=control-group`, a root-only broker service, and a narrow capability bounding set. It intentionally does not grant `CAP_SYS_ADMIN`. The exact sandbox and capability set still requires live qualification on each supported systemd/kernel family. Do not weaken the service boundary to make a failing probe pass.

## Deliberate limitations

- No application `Run` or `Exec` operation exists in the agent protocol.
- No durable tenant subordinate-ID allocator or per-tenant UID/GID range reservation is integrated yet; the startup mapping is a disposable one-ID proof.
- No workload I/O device resolver exists yet; tenants cannot set raw major/minor values.
- No per-tenant workload scheduling, I/O accounting policy, OOM remediation or autoscaling exists yet.
- No durable cgroup journal or desired/observed workload reconciler is wired to Cloud's job engine yet.
- `workload-*` cgroups block startup until the future reconciler is implemented; they are not silently deleted.
- The unit template is not installed by packaging yet.
- P09 has not been compiled or run against a real delegated cgroup v2 hierarchy in this environment.

## Required qualification before P10 workload launch

1. Build and test the affected Rust crates with the pinned toolchain.
2. Run the broker from the provided systemd service template in a disposable Linux VM with cgroup v2 and delegated `cpu`, `memory`, `pids`, and optionally `io` controllers.
3. Verify all controller writes/readbacks, clone-time cgroup membership, freezer transitions, `cgroup.kill`, process reaping and empty-cgroup removal from kernel state.
4. Inject broker/agent termination between cgroup creation, limit application, clone, mapping, release and cleanup.
5. Verify restart prunes only empty `probe-*` cgroups and refuses every `workload-*` cgroup until state-aware reconciliation exists.
6. Run stress tests for PID limits, memory OOM-group behavior, CPU throttling and I/O limits on a known block device.
7. Obtain an independent review of the systemd delegation and privileged service configuration.

## Additional admission parity

The cgroup manager independently enforces the same CPU quota ceiling as the WorkloadSpec API and requires configured memory.high values to be at least 1 MiB and no greater than memory.max. Internal callers cannot bypass these bounds.
