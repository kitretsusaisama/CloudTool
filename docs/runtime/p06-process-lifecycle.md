# P06 — Dedicated single-threaded process lifecycle agent

## Scope

P06 introduces a separate `sovereign-runtime-agent` process behind the
Tokio-based `sovereign-runtime-broker`. It exists because the Kiri Linux agent
uses fork-like `clone3` semantics without `CLONE_VM`; that path must not run
inside the broker's multi-threaded Tokio runtime. The agent is a dedicated
blocking process and verifies that it has exactly one OS thread before each
fork-like operation.

P06 is a lifecycle proof, not yet a tenant workload launcher. It creates a
child in fresh user, PID, mount, UTS, IPC, cgroup and network namespaces. The
child waits on an inherited synchronization socket. The parent obtains a
pidfd from `clone3(CLONE_PIDFD)`, verifies the namespace handles, applies
`setgroups=deny`, `uid_map` and `gid_map` through the pidfd-bound P04 helper,
then releases the child. The child verifies PID 1 and namespace UID/GID 0,
exits using `_exit`, and the parent observes and reaps it.

No rootfs is mounted, no image entrypoint is run, no network interface is
configured, no cgroup limits are applied, and no public broker launch RPC is
exposed in P06. Those effects require subsequent filesystem, cgroup, image,
network and recovery phases.

## Process boundary

- The broker starts the sibling `sovereign-runtime-agent` executable using an
  inherited Unix socket descriptor duplicated to FD 198.
- The agent verifies `SO_PEERCRED` identifies its direct root-owned parent.
- The agent is a separate executable and has no Tokio runtime.
- Internal IPC uses a 4-byte big-endian length prefix and a 64 KiB maximum
  JSON frame. The broker client uses read/write timeouts and request IDs.
- The agent only accepts `Ping`, `ProbeUserNamespace` and `Shutdown`.
- No generic command, path, mount, network, syscall or workload launch RPC is
  present.
- Broker startup refuses to continue unless it is confirmed to run in the
  initial user namespace, has effective `CAP_SETUID` and `CAP_SETGID`, and
  the host capability probe confirms user-namespace creation.

## Child gate ordering

1. Validate the proposed map and verify the executor is single-threaded.
2. Create the synchronization channel and prepare `clone_args` before clone.
3. Call `clone3` with `CLONE_PIDFD` and the seven namespace flags.
4. Child branch: close the parent's channel endpoint; block in `read`; do not
   allocate, log, lock, format errors or run Rust destructors.
5. Parent branch: close the child's endpoint; convert the returned pidfd into
   `TargetProcess`; verify that the returned PID matches the pidfd identity.
6. Verify each child namespace inode differs from the agent's namespace inode.
7. Write `setgroups=deny`, then `uid_map`, then `gid_map` while the child is
   still blocked.
8. Send the release byte only after all map writes succeed.
9. Poll the pidfd with a bounded deadline, then `waitpid` the direct child.
10. On any failure before release, close the parent gate so the child observes
    EOF and exits even if signal syscalls are filtered; then request SIGKILL
    through pidfd (falling back to `kill(pid)` only while the child is unreaped)
    and reap before returning. After release, the child has only bounded
    identity checks and `_exit` remaining.

## Important limitations

- The initial P06 proof uses a disposable one-ID map to the configured
  Sovereign client UID/GID. It is not a tenant mapping allocator and does not
  read or reserve subordinate ID ranges. Durable, unique per-workload
  reservations must be implemented before any tenant process launch.
- The agent inherits the broker's privileged credentials. This slice
  separates the unsafe single-threaded execution requirement from Tokio; it
  does not yet establish a complete Linux capability partition between the
  broker and executor. A later hardening phase must make the broker's
  privileges minimal and ensure only the execution component can mutate
  namespaces, cgroups, mounts and firewall state.
- The namespace probe is intentionally stricter than minimum functionality:
  all seven namespace types must be available and distinct. Hosts that lack
  one are rejected by the lifecycle proof rather than silently weakening the
  isolation contract.
- `pidfd_send_signal` and `pidfd` are required for normal supervision. A
  numeric-PID kill fallback is used only while the child remains an unreaped
  direct child, so the PID cannot yet be reused.
- The broker and agent binaries must be installed as root-owned executables
  in a root-owned, non-group/world-writable directory. The broker expects the
  agent beside itself by default; `--agent-path` is available for packaging.

## Validation

Unit tests cover exit-status decoding and the single-thread precondition.
An ignored live test is provided for a disposable Linux VM:

```sh
cargo test -p sovereign-runtime-agent -- --ignored --test-threads=1
```

The live test requires initial-user-namespace root, `CAP_SETUID`,
`CAP_SETGID`, `clone3`, pidfd support, `/proc` namespace handles, and all
requested namespace types. It must not be run on a production host without
a prior maintenance approval.

This repository snapshot has not been compiled or executed in the current
build environment because `rustc`, `cargo` and `rustfmt` are unavailable.
The test is present but has not passed here.

## Additional regression coverage

The P06 agent now also has protocol regression tests for request/version/ID
round-tripping, rejection of unknown operation variants and fields, and
rejection of zero-length or oversized IPC frames before body allocation. The
lifecycle error paths close the parent side of the child gate before cleanup,
so a child still waiting for release observes EOF and can exit even when a
host seccomp policy blocks signal syscalls. pidfd polling retries `EINTR`
without extending the original deadline.
`AgentProcess::drop` temporarily reduces its shutdown-write timeout to 100 ms
so broker teardown does not wait on the full normal operation timeout before
issuing its SIGKILL fallback.

Run the reproducible local gate with:

```sh
scripts/verify-runtime-p06.sh
```

That gate performs workspace formatting validation, Clippy with warnings as
errors for the runtime agent/broker/host crates, and the relevant unit tests.
The ignored live-kernel test remains opt-in through
`SOVEREIGN_RUN_LIVE_KERNEL_TESTS=1` and must only be run on a disposable Linux
VM with the required capabilities.
