# P08 — Mount namespace and storage lifecycle

## Status

Implemented source slice, awaiting Rust compilation and live Linux qualification. P08 is a **disposable mount-namespace probe**, not an application workload launcher.

## Scope implemented

- Broker/agent operation `ProbeMountNamespace` with protocol version 2.
- Strict, bounded mount-plan validation (`deny_unknown_fields`, at most 64 data volumes, normalized absolute destinations).
- Descriptor-pinned lower, upper, work, merged, volume and device sources.
- Component-by-component no-symlink path opening; managed volume sources must retain the same kernel mount ID as the configured volume root, rejecting bind/submount crossings beneath that root.
- Rootfs/OverlayFS UID/GID ownership-map fingerprint equality check before `clone3`.
- One effective OCI-composed rootfs lower directory.
- Private mount propagation in a fresh mount namespace.
- OverlayFS root with `nodev,nosuid,userxattr,redirect_dir=off,metacopy=off,index=off`; optional read-only root.
- Read-only `/proc` with `hidepid=2`, empty read-only `/sys`, isolated `/dev`, `/run`, `/tmp`, `/dev/shm`, and a private `devpts` instance.
- Per-tmpfs byte and inode ceilings (`size=` plus `nr_inodes=`) to bound both data and metadata consumption.
- Only `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`, and `/dev/urandom` are exposed.
- Runtime-managed mountpoint directories in the workload upper layer are no-follow traversed and normalized to the mapped container-root owner and mode before mounting. Volume destination directories are no-follow traversed but retain application metadata.
- Bind-mounted named volumes must be beneath the configured root, no-follow traversed, directory-only, owned at the source root by the mapped container root, and not group/other writable.
- Volume binds are non-recursive and remounted `nosuid,nodev,noexec`; read-only is applied when requested.
- The child verifies the mounted filesystem magic and effective per-mount flags through descriptors before returning success; a syscall success alone is not treated as proof that `ro`, `nodev`, `nosuid`, or `noexec` took effect.
- Mounts are captured with `open_tree(2)` descriptors and explicitly unmounted in reverse order. Successful unmounts are removed from the in-memory mount ledger; failed unmounts remain eligible for a retry. `MNT_DETACH` is never used.
- Bind mounts verify `(st_dev, st_ino)` of the mounted tree against the descriptor-pinned source after mount and remount. A successful bind syscall is not accepted unless the visible inode is the exact pinned source inode.
- The legacy `umount2(2)` interface has no mount-FD unmount operation. Cleanup resolves `/proc/self/fd/<original-target-fd>` and removes the topmost mount at that pinned mountpoint. This is bounded to the disposable child namespace: no tenant workload executes, mount targets are fixed by the plan, and no concurrent actor is admitted into that namespace. A long-lived workload implementation must either retain this invariant (including denying tenant `CAP_SYS_ADMIN` and mount-related syscalls) or move to a mount-ID-aware lifecycle with explicit reconciliation before it accepts untrusted workloads.
- A gated namespace child is observed and reaped through pidfd. Any incomplete probe fails; child exit is the final namespace cleanup boundary.

## Trust boundaries

1. The control plane does not supply arbitrary mount syscalls, filesystem types, mount flags, or host source FDs.
2. The privileged agent validates the serialized plan and opens approved sources before creating the namespace child.
3. The child receives only already-opened descriptors and executes a fixed mount sequence.
4. The agent remains single-threaded for the `clone3` child branch. Do not move this operation into Tokio worker threads.
5. The user namespace mapping must have the exact same canonical fingerprint used by the image/rootfs extraction store.

## Important limitations

- No `pivot_root`, `chroot`, application `exec`, cgroup attachment, workload network setup, hostname application, runtime secrets, or container init is performed.
- The `/sys` mount is an empty read-only tmpfs, not a filtered sysfs view.
- `/dev` is intentionally minimal; additional devices require an explicit allowlist and device-policy design.
- Bind volume validation checks the source directory's owner and mode, same-mount ancestry and exact bind inode, but does not yet recursively verify every descendant's ownership or hard-link topology. The volume provisioner must normalize data to the workload mapping before P08 admission; recursive validation/normalization remains a release gate before untrusted tenant data is accepted.
- The in-memory mount ledger is scoped to this short-lived probe. Persistent mount ownership records, active workload mount reconciliation, and crash recovery belong to the long-lived runtime lifecycle and must be implemented before workloads remain mounted across agent operations.
- A successful static check does not prove OverlayFS options or bind-remount behavior on every supported kernel/filesystem combination.

## Required kernel and filesystem qualification

- Linux kernel with `clone3`, pidfds, user namespaces, mount namespaces, cgroup v2 and `open_tree(2)` (Linux 5.2+).
- OverlayFS must support unprivileged mounting in the created user namespace with `userxattr` and the configured upper filesystem must provide the required xattr/d_type semantics.
- Upper and work directories must be on the same filesystem; the work directory and mountpoint must be empty before mounting.
- Rootless/userns OverlayFS behavior varies by kernel configuration and backing filesystem; capability discovery must test actual mountability, not infer it from kernel version alone.

## Test strategy

### Unit tests

- Reject runtime-managed destinations (`/proc`, `/sys`, `/dev`, `/run`, `/tmp`, `/`).
- Reject `.`/`..`, nested destinations, duplicate destinations and excessive volume counts.
- Reject source paths outside the configured volume root and symlinked path components.
- Reject non-mapped volume roots and group/other-writable volume roots.
- Reject a runtime mapping that differs from the extraction/OverlayFS ownership-map fingerprint.
- Test protocol version and strict-field behavior.

### Live tests (disposable Linux VM only)

Run `cargo test -p sovereign-runtime-agent live_mount_tests -- --ignored --test-threads=1` as initial-namespace root in a disposable VM with user namespaces, OverlayFS, procfs/devpts and the required device nodes. Assert each mount is visible in the child mount namespace, read-only flags are applied, volume contents are visible, teardown unmounts every mount in reverse order, and the child is reaped.

### Release gates still required

- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets`
- `cargo test --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- Live tests on supported distro/kernel/filesystem matrix.
- Failure injection after every successful mount operation; verify no mounts survive after child exit and no upper/work directories are deleted while referenced.
- Demonstrate that the namespace is not exposed to any untrusted process while the legacy `umount2` cleanup path is used; reject tenant `CAP_SYS_ADMIN` and mount/umount syscall grants unless a stronger mount-identity lifecycle is implemented.
- OverlayFS regression suite including read-only root, xattrs, rename/unlink, whiteouts, hardlinks, sparse files, fsync, ENOSPC and backing filesystem errors.
