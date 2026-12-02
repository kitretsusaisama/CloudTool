#!/usr/bin/env python3
"""Static, toolchain-independent checks for Sovereign P08.

This verifies workspace metadata, local crate wiring and critical P08 source
invariants. It does not compile Rust, execute unit tests, or exercise Linux
mount syscalls; those require the Rust toolchain and a disposable Linux VM.
"""
from __future__ import annotations

import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[1]

def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")

def check(condition: bool, label: str) -> None:
    print(("PASS " if condition else "FAIL ") + label)
    if not condition:
        raise SystemExit(1)

def parse_toml(path: pathlib.Path):
    return tomllib.loads(path.read_bytes().decode("utf-8-sig"))

manifests = [ROOT / "Cargo.toml", *sorted((ROOT / "crates").glob("*/Cargo.toml"))]
for manifest in manifests:
    parse_toml(manifest)
lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
locked_names = {item["name"] for item in lock["package"]}
required_crates = {
    "sovereign-runtime-agent",
    "sovereign-runtime-api",
    "sovereign-runtime-broker",
    "sovereign-runtime-client",
    "sovereign-runtime-host",
    "sovereign-runtime-image",
    "sovereign-runtime-rootfs",
}
check(required_crates <= locked_names, "runtime crate packages are represented in Cargo.lock")

local_dependencies = 0
for manifest in (ROOT / "crates").glob("*/Cargo.toml"):
    package = parse_toml(manifest)
    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        for dependency, specification in package.get(section, {}).items():
            if isinstance(specification, dict) and "path" in specification:
                target = (manifest.parent / specification["path"] / "Cargo.toml").resolve()
                if not target.is_file():
                    raise SystemExit(f"FAIL {manifest.parent.name}:{dependency} local path does not resolve: {target}")
                local_dependencies += 1

mount = read("crates/sovereign-runtime-rootfs/src/mount.rs")
agent = read("crates/sovereign-runtime-agent/src/executor.rs")
protocol = read("crates/sovereign-runtime-agent/src/protocol.rs")
server = read("crates/sovereign-runtime-agent/src/server.rs")
path_source = read("crates/sovereign-runtime-rootfs/src/path.rs")
overlay = read("crates/sovereign-runtime-rootfs/src/overlay.rs")
# Remove line comments for the negative syscall check. The project code has no
# multiline comments containing executable token fragments in this file.
mount_code = "\n".join(line.split("//", 1)[0] for line in mount.splitlines())

invariants = {
    "mount propagation is recursively private": "MS_REC | libc::MS_PRIVATE" in mount,
    "OverlayFS lower is constrained to one composed rootfs": "if self.lower_dirs.len() != 1" in overlay and "exactly one OCI-composed rootfs lower directory" in overlay,
    "OverlayFS has nodev and nosuid": "libc::MS_NODEV | libc::MS_NOSUID" in mount,
    "procfs is readonly and hidepid=2": "Some(c\"hidepid=2\")" in mount,
    "tmpfs has byte and inode limits": "nr_inodes={inodes}" in mount,
    "volume sources are confined to one mount ID": "source_mount_id != volume_root_mount_id" in mount,
    "device exposure uses explicit allowlist": all(f'("{name}"' in mount for name in ("null", "zero", "full", "random", "urandom")),
    "bind-mount exact source inode is verified": "verify_same_inode(source_fd, mounted.as_raw_fd()" in mount,
    "mounted filesystem types and flags are verified": "verify_filesystem(&root, Some(OVERLAYFS_SUPER_MAGIC)" in mount and "verify_mount_flags(" in mount,
    "no lazy unmount syscall is present": "MNT_DETACH" not in mount_code,
    "mount ledger tears down in reverse order": "self.mounts.drain(..).rev()" in mount,
    "mount path root traversal pins components": "libc::O_NOFOLLOW" in path_source and "libc::openat(" in path_source,
    "probe operation is part of strict protocol": "ProbeMountNamespace" in protocol and "deny_unknown_fields" in protocol,
    "agent dispatches the mount probe": "probe_mount_namespace(&mapping, &plan)" in server,
    "namespace mapping is applied before release": agent.index("apply_user_namespace_mapping(&target, mapping)", agent.index("pub(crate) fn probe_mount_namespace")) < agent.index("parent_gate.write_all(&[CHILD_RELEASE])", agent.index("pub(crate) fn probe_mount_namespace")),
    "probe child invokes only fixed mount plan and never an image command": "prepared.execute_probe().is_ok()" in agent and "execve" not in agent[agent.index("unsafe fn child_mount_wait_for_release"):agent.index("fn verify_namespace_set")],
}
for label, condition in invariants.items():
    check(condition, label)

check((ROOT / "docs/runtime/P08-mount-lifecycle.md").is_file(), "P08 scope and trust-boundary documentation exists")
check((ROOT / "scripts/verify-runtime-p08.sh").is_file(), "compiler/live-kernel validation entrypoint exists")
print(f"PASS parsed {len(manifests)} Cargo manifests, {len(lock['package'])} lockfile packages, and {local_dependencies} local path dependencies")
print("LIMITATION Rust compilation/tests and live mount syscalls are not performed by this static checker.")
