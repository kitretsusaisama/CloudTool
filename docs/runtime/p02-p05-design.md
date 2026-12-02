# P02–P05: Native runtime foundation

**Status:** Implemented in source; compiler and runtime qualification pending.
**Scope:** Typed API, Linux capability inventory, user-namespace map primitives, privileged local IPC boundary.
**Explicit non-goal:** This release does not launch or stop containers.

## Component ownership

```text
sovereign (control plane)
  ├── sovereign-runtime-api       pure wire/workload contracts
  └── sovereign-runtime-client    unprivileged UDS client
            │ length-prefixed JSON, max 1 MiB
            ▼
sovereign-runtime-broker          root-owned, Linux-only
  ├── SO_PEERCRED UID/GID policy
  ├── bounded connections and deadlines
  └── read-only request dispatch
            │
            ▼
sovereign-runtime-host            Linux probes and userns primitives
```

The broker is intentionally a different process from the HTTP/CLI control plane. The public control plane must never run as root merely to manipulate container processes.

## Protocol v1

Request envelope:

- `protocol`: `{ major, minor }`.
- `request_id`: non-nil UUID used for correlation.
- `deadline_unix_ms`: optional absolute deadline, no more than 30 seconds ahead.
- `body`: tagged request variant.

Response envelope:

- `protocol`: broker protocol version.
- `request_id`: exact copy of request id.
- `outcome`: tagged success body or stable error category.

Supported operations are read-only `Ping`, `GetBrokerInfo`, `GetHostCapabilities` and `ValidateUserNamespaceMap`. New side-effecting operations require a new ADR, authorization claims, idempotency key, operation journal semantics and a crash-recovery specification.

## Host capability semantics

Probe states are `available`, `unavailable`, `blocked` and `unknown`. They must not be collapsed into booleans:

- `ENOSYS` means the kernel does not implement the syscall.
- `EPERM`/`EACCES` means the attempted operation was blocked by privilege or policy; it does not prove the syscall is absent.
- `EFAULT`/`EINVAL`/`ESRCH` from intentionally invalid non-mutating arguments can prove syscall presence, but not that a real workload request will be admitted.
- Presence of `/proc/self/ns/user` proves only that the current process has a user namespace handle. The explicit `clone3(CLONE_NEWUSER)` probe is used to test namespace creation.
- Presence of the `nft` executable does not prove `CAP_NET_ADMIN`, usable netfilter hooks or a conflict-free host firewall configuration.
- `cgroup.controllers` visibility does not prove the required controllers are enabled for the broker's child cgroups. Available and enabled controllers are reported separately.

A capability report is evidence for admission policy, not an automatic grant. Host capability changes must invalidate cached admission decisions.

## User namespace mapping rules

1. Service-account subordinate UID/GID ranges come from `/etc/subuid` and `/etc/subgid` or an explicitly managed equivalent.
2. A durable allocator reserves a unique range pair per workload/tenant. The helper in this slice validates an existing reservation; it does not allocate one.
3. Namespace root (inside UID/GID 0) maps to non-zero subordinate host IDs.
4. ID ranges are non-empty, non-overflowing, non-overlapping, ordered by inside ID and limited to five extents in protocol v1.
5. `setgroups` is written as `deny` before `gid_map`.
6. The child is created with `CLONE_NEWUSER` and a pidfd, then blocks on a synchronization gate. It must not enter the image rootfs or execute user code until `uid_map` and `gid_map` both succeed.
7. Any partial mapping failure kills and reaps the child, releases the reservation through an idempotent cleanup record and leaves no runnable process.

## Broker socket policy

Production launch command (substitute the service account UID):

```sh
sudo install -d -o root -g root -m 0711 /run/sovereign
sudo /usr/bin/sovereign-runtime-broker \
  --socket /run/sovereign/runtime.sock \
  --client-uid 995
```

The socket is owned by the configured unprivileged client UID and mode `0600` by default. If an effective GID is explicitly configured, it is owned by that GID and mode `0660`; broker-side `SO_PEERCRED` verifies the peer UID and effective GID. The broker requires every socket-path directory to be root-owned, non-symlinked, non-group/world-writable and searchable by the client. The example uses `0711`: clients can traverse the directory but cannot list or mutate it, while the socket's `0600` mode remains the connection gate. The broker does not create directories; provision them through systemd-tmpfiles or the package manager. Do not make `/run/sovereign` writable by the control-plane account.

The broker also requires effective UID 0 in the initial user namespace. UID 0 inside a nested/rootless user namespace is not host root and is not accepted as a valid host runtime broker identity.

The broker is Linux-only. Its v1 request set is read-only and does not require broad kernel capabilities beyond the socket ownership setup. A future P06 service unit must receive only the capabilities required for its implemented operations and must be reviewed against systemd sandbox settings rather than copying a permissive generic root service.

## Migration rule

The Cloud/Sovereign deployment path remains on its explicitly selected transitional adapter until native runtime lifecycle, health, logs, exec, stop, cleanup and recovery are implemented and validated. There is no automatic fallback from a failed native operation to Docker: once native runtime is selected for a deployment, fail visibly rather than execute the same request on a different backend.
