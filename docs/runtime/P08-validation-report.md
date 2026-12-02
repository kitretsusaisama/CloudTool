# P08 validation report

## Scope

This report covers the P08 constrained mount-namespace probe in the source tree derived from the exact P07 Slice 04 archive.

P08 is not a production workload launcher. The probe mounts a constrained rootfs and its pseudo-filesystems in a disposable child mount namespace, verifies the resulting filesystems and mount flags, explicitly unmounts in reverse order, and exits. Application `exec`, `pivot_root`, cgroup attachment, workload networking, secret injection, and persistent mount ownership are not enabled.

## Source provenance

- Parent baseline: `Sovereign-Implementation-Slice-04-P07.zip`
- Parent archive SHA-256: `9ad6b192c107b97c4a576bd964da51c5d79c28b94acdd69d46428944636144f0`
- The P07 archive was extracted and byte-for-byte compared with the P08 patch baseline before changes were generated.
- P08 adds `scripts/verify-runtime-p08-static.py` and P08 mount-lifecycle documentation, and changes the rootfs and runtime-agent implementation described in `P08-mount-lifecycle.md`.

## Static checks executed

- `scripts/verify-runtime-p08-static.py`: passed all 18 P08 invariants.
- Parsed 33 Cargo manifests, including the pre-existing UTF-8 BOM manifest.
- Parsed 611 Cargo.lock package records.
- Resolved 63 local Cargo path dependencies.
- `bash -n scripts/verify-runtime-p08.sh`: passed.
- Python bytecode compilation of `scripts/verify-runtime-p08-static.py` and `scripts/runtime-source-audit.py`: passed; generated `__pycache__` was removed.
- Checked the P07 archive extraction against the patch baseline: no differences.

The static checker validates source structure and repository metadata. It does not compile Rust or invoke kernel mount operations.

## Execution blockers in this environment

- `cargo`, `rustc` and `rustfmt` are not installed.
- Kernel: Linux 6.18.57.
- Effective capabilities do not include `CAP_SYS_ADMIN`.

Therefore these checks were not run:

- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets`
- `cargo test -p sovereign-runtime-rootfs`
- `cargo test -p sovereign-runtime-agent`
- `cargo clippy -p sovereign-runtime-rootfs -p sovereign-runtime-agent --all-targets -- -D warnings`
- Ignored live mount-namespace test.

No claim is made that P08 compiles, passes unit tests, or has passed live kernel qualification.

## Security and lifecycle limitations

1. `umount2(2)` has no mount-FD unmount primitive. P08 resolves the pinned original target via `/proc/self/fd`, performs normal non-lazy unmounts in reverse order, and does not admit an application process into the disposable namespace. A long-lived runtime must preserve this trust boundary, deny tenant mount authority, or implement a stronger mount-identity lifecycle before enabling workloads.
2. Volume admission verifies the source root owner/mode and same-mount ancestry, and verifies the mounted bind inode against the pinned source. Recursive descendant ownership and hard-link topology validation remain outstanding.
3. `/sys` is an empty read-only tmpfs, not filtered sysfs.
4. Persistent mount ownership records and active-workload crash reconciliation are not implemented.
5. No workload `exec` is available through this probe.

## Required next validation environment

Use a disposable Linux VM with the required user/mount/PID namespace support, OverlayFS, procfs, devpts, device nodes, `open_tree(2)`, and the required capabilities. Run the full verification script, then the ignored live test, followed by fault injection after every mount operation. The live suite must prove that mounts do not survive child exit, that failed unmounts block success, and that upper/work/lower stores are not deleted while referenced.
