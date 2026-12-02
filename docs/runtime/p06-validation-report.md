# P06 implementation and validation report

Date: 2026-11-21

## Scope

This report records the P06 dedicated single-threaded process lifecycle agent
added to the uploaded Sovereign control-plane source snapshot. It is not a
production qualification or security certification.

## Source inputs

- `Cloud.zip` SHA-256: `ddf9093577195af29cc96fc42038a5821025f42514a322350a0dc1a2d315bd86`
- `kiri-main.zip` SHA-256: `16244f586d0f192c2f3d280609d04a3586eb5477bd367dd646e4012a37e27c08`
- The supplied archives did not contain `.git` metadata; a corresponding
  upstream commit must be pinned separately before maintaining a fork.

## Implemented

- Separate `sovereign-runtime-agent` library and executable crate.
- Broker-to-agent inherited Unix socket IPC on FD 198.
- Versioned request envelope, UUID correlation, strict JSON fields, 64 KiB
  frame bound and broker-side operation deadlines.
- Agent peer identity check using `SO_PEERCRED`, requiring the direct
  root-owned broker parent.
- Trusted executable and directory-chain checks before agent startup.
- Single-thread precondition before fork-like `clone3` process creation.
- `clone3(CLONE_PIDFD)` with new user, PID, mount, UTS, IPC, cgroup and network
  namespaces.
- Gated child release only after pidfd identity, namespace inode and
  `setgroups=deny` / UID-map / GID-map checks succeed.
- pidfd polling, bounded wait, pidfd signalling, failure-gate closure and
  direct-child reaping.
- Startup lifecycle proof before the broker opens its public socket.
- Protocol, framing and wait-status regression tests, plus one ignored live
  kernel test for a disposable Linux VM.

## Deliberately not implemented in P06

- Application workload execution or generic process/command RPC.
- OCI layer extraction, rootfs construction, overlay mounts or volumes.
- cgroup creation/delegation and per-workload CPU, memory, PID or I/O limits.
- veth, bridge, IPAM, nftables, DNS, ingress, egress or port publishing.
- Durable tenant subordinate-ID allocation.
- Runtime operation journal, crash recovery and idempotent workload lifecycle.
- Complete capability separation between control broker and executor.

The broker and agent still share privileged credentials. The separate process
is primarily a concurrency and process-creation safety boundary, not the final
least-privilege boundary.

## Static checks executed

- 32 Cargo manifests parsed as TOML (UTF-8 BOM tolerant).
- Cargo.lock parsed as TOML.
- All 30 workspace members have lockfile package entries.
- All declared local path dependencies resolve to a Cargo manifest.
- All repository JSON files parsed successfully.
- P06 source guardrails checked: peer credentials, frame bound, protocol
  versioning, `clone3`, `CLONE_PIDFD`, mapping-before-release path,
  single-thread precondition, and absence of workload/command/mount/network
  mutation RPCs.
- `scripts/verify-runtime-p06.sh` passed `bash -n` syntax validation.
- Patch application was separately tested against a clean copy of the
  uploaded Cloud source before release.

## Not executed

The current build environment has no `rustc`, `cargo`, `rustfmt` or
`clippy-driver`. Consequently, the following have **not** been run:

- `cargo fmt --all -- --check`
- `cargo check` / `cargo build`
- `cargo test`
- Clippy
- ignored live namespace test
- bare-metal Linux integration or failure-injection tests
- host-escape penetration testing

No Rust compilation or runtime test is claimed as passing.

## Required next verification

Run `scripts/verify-runtime-p06.sh` with the project's pinned Rust toolchain.
Then run the ignored lifecycle test on an approved disposable Linux VM with
initial-user-namespace root, the required capabilities and namespace support.
Only after these pass should P07 add OCI image layer and rootfs assembly.
