#!/usr/bin/env python3
"""Toolchain-independent source invariants for Sovereign P09.

This is not a Rust parser, compiler, unit-test runner or live cgroup test.
It checks workspace metadata and security/lifecycle design markers only.
"""
from __future__ import annotations

import pathlib
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[1]

def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")

def check(condition: bool, label: str) -> None:
    print(("PASS " if condition else "FAIL ") + label)
    if not condition:
        raise SystemExit(1)

def parse_toml(path: pathlib.Path):
    return tomllib.loads(path.read_text(encoding="utf-8-sig"))

manifests = [ROOT / "Cargo.toml", *sorted((ROOT / "crates").glob("*/Cargo.toml"))]
for manifest in manifests:
    parse_toml(manifest)
lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
packages = {item["name"]: item for item in lock["package"]}
required_packages = {
    "sovereign-runtime-agent",
    "sovereign-runtime-api",
    "sovereign-runtime-broker",
    "sovereign-runtime-cgroup",
    "sovereign-runtime-host",
}
check(required_packages <= packages.keys(), "all P09 runtime crates are represented in Cargo.lock")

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

cgroup = read("crates/sovereign-runtime-cgroup/src/manager.rs")
api = read("crates/sovereign-runtime-api/src/workload.rs")
agent = read("crates/sovereign-runtime-agent/src/executor.rs")
agent_protocol = read("crates/sovereign-runtime-agent/src/protocol.rs")
agent_server = read("crates/sovereign-runtime-agent/src/server.rs")
agent_client = read("crates/sovereign-runtime-agent/src/client.rs")
broker = read("crates/sovereign-runtime-broker/src/server.rs")
unit = read("crates/sovereign/src/scripts/sovereign-runtime-broker.service")
live_gate = read("scripts/verify-runtime-p09.sh")

checks = {
    "cgroup manager verifies cgroup v2 filesystem magic": "CGROUP2_SUPER_MAGIC" in cgroup and "fstatfs" in cgroup,
    "broker resolves its own systemd service cgroup rather than accepting a client path": "current_process_cgroup_path()" in cgroup and "unit_name.ends_with(\".service\")" in cgroup,
    "broker moves into control leaf before enabling subtree controllers": cgroup.index('write_control(&control, "cgroup.procs"') < cgroup.index("Self::open_inner(&path, true, expected.as_ref())"),
    "domain/no-internal-process boundary is checked": "ensure_domain_cgroup" in cgroup and "ensure_empty_parent" in cgroup,
    "cgroup directories are opened descriptor-relative with O_NOFOLLOW": "libc::openat(" in cgroup and "libc::O_NOFOLLOW" in cgroup,
    "required cpu/memory/pids controllers are explicit": 'REQUIRED_CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"]' in cgroup,
    "I/O controller is optional and non-default policy fails closed": 'OPTIONAL_CONTROLLERS: [&str; 1] = ["io"]' in cgroup and "non-default io_weight requested" in cgroup,
    "delegated workload subtree depth and descendant count are bounded": '"cgroup.max.depth", "1"' in cgroup and '"cgroup.max.descendants", "4096"' in cgroup,
    "workload cgroup is configured before a directory FD is returned": "apply_limits(&dir" in cgroup and "verify_applied_limits(&dir" in cgroup,
    "memory OOM group, memory high/max/swap controls are applied": all(f'"{name}"' in cgroup for name in ("memory.oom.group", "memory.high", "memory.max", "memory.swap.max")),
    "CPU quota/weight and PID ceiling are applied": all(f'"{name}"' in cgroup for name in ("cpu.max", "cpu.weight", "pids.max")),
    "I/O weight and per-device I/O ceilings are implemented": all(f'"{name}"' in cgroup for name in ("io.weight", "io.max")),
    "critical controls are read back including OOM group": "verify_applied_limits" in cgroup and "memory_oom_group" in cgroup,
    "resource telemetry includes memory events, CPU, PIDs, I/O and PSI": all(name in cgroup for name in ("memory.events", "cpu.stat", "pids.events", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure")),
    "required telemetry counters fail closed instead of defaulting malformed data to zero": (
        "parse_flat_counters" in cgroup
        and "required_counter" in cgroup
        and "unwrap_or(0)" not in cgroup[cgroup.index("fn parse_pids_events"):cgroup.index("fn parse_pressure")]
    ),
    "available PSI and I/O telemetry parse errors propagate to callers": "transpose()?" in cgroup and "parse_pressure(&value)" in cgroup,
    "PSI parser rejects malformed and unsupported fields": "unsupported field {key}" in cgroup and '"PSI average outside 0..=100 percent"' in cgroup,
    "process membership rejects malformed and zero PID entries": "cgroup.procs line {} is not a valid host PID" in cgroup and "contains PID zero" in cgroup and "found |= pid == host_pid" in cgroup,
    "cgroup teardown requires both visible and dying descendant counters": (
        'required_counter(&stat, "nr_descendants", "cgroup.stat")' in cgroup
        and 'required_counter(&stat, "nr_dying_descendants", "cgroup.stat")' in cgroup
        and "dying child cgroups" in cgroup
    ),
    "workload hierarchy depth and descendant limits are read back exactly": (
        "MAX_WORKLOAD_CGROUP_DEPTH" in cgroup
        and "MAX_WORKLOAD_CGROUP_DESCENDANTS" in cgroup
        and "verify_workload_hierarchy_limits(&workloads)" in cgroup
        and "kernel readback did not match workload hierarchy limits" in cgroup
    ),
    "cgroup2 mount discovery checks all matching mount views": (
        "resolve_cgroup2_mount_path" in cgroup
        and "current_path.strip_prefix(&mount_root) else { continue }" in cgroup
        and "no cgroup2 mount covers the process membership path" in cgroup
    ),
    "freeze/thaw waits for cgroup.events state": "cgroup.freeze" in cgroup and 'wait_event("frozen"' in cgroup,
    "subtree termination uses cgroup.kill without PID-list fallback": '"cgroup.kill"' in cgroup and 'wait_event("populated", 0' in cgroup and "PID-list fallback" in cgroup,
    "cgroup removal requires kernel-reported emptiness": "ensure_unpopulated" in cgroup and "AT_REMOVEDIR" in cgroup,
    "P09 defaults remain strict; P10 persistent cgroups require registry allowlisting": (
        'strip_prefix("probe-")' in cgroup
        and 'expected_workloads.is_none_or(|expected| !expected.contains(&id))' in cgroup
        and 'pub fn open_for_current_process_reconciliation(expected_workloads: &[Uuid])' in cgroup
        and 'Self::open_for_current_process_reconciliation(&[])' in cgroup
        and 'pub fn adopt_workload(' in cgroup
    ),
    "only empty disposable probe cgroups are pruned": "prune_empty_stale_probe_cgroups" in cgroup and "events.populated" in cgroup,
    "workload API bounds memory/high/swap and requires bounded swap": "memory_max_bytes must be between 1 MiB and 1 EiB" in api and "memory_high_bytes must be between 1 MiB" in api and "memory_swap_max_bytes must be bounded" in api,
    "cgroup manager independently enforces API CPU quota and memory-high ceilings": "quota > 1_000_000_000" in cgroup and "memory.high must be in 1 MiB..=memory.max" in cgroup,
    "workload API bounds CPU/PID and I/O weights": "cpu_period_us must be between 1000 and 1000000" in api and "pids_max exceeds" in api and "io_weight must be between" in api,
    "agent protocol has a typed cgroup lifecycle probe": "ProbeCgroupLifecycle" in agent_protocol and "CgroupLifecycleProbeReport" in agent_protocol,
    "agent receives cgroup FD 197 and IPC FD 198": "AGENT_CGROUP_FD: i32 = 197" in read("crates/sovereign-runtime-agent/src/lib.rs") and "AGENT_IPC_FD: i32 = 198" in read("crates/sovereign-runtime-agent/src/lib.rs"),
    "agent adopts an inherited cgroup FD and verifies root broker peer": "from_workloads_fd" in agent_server and "verify_root_broker_peer" in agent_server,
    "agent client duplicates and transfers fixed descriptors": "F_DUPFD_CLOEXEC" in agent_client and "AGENT_CGROUP_FD" in agent_client and "AGENT_IPC_FD" in agent_client,
    "clone3 uses CLONE_INTO_CGROUP with target cgroup FD": "CLONE_INTO_CGROUP" in agent and "cgroup: cgroup.as_raw_fd() as u64" in agent,
    "agent verifies cgroup.procs membership before releasing the gated child": "contains_process(host_pid)" in agent and agent.index("contains_process(host_pid)", agent.index("probe_cgroup_lifecycle")) < agent.index("parent_gate.write_all(&[CHILD_RELEASE])", agent.index("probe_cgroup_lifecycle")),
    "agent verifies freezer and cgroup.kill lifecycle": "freeze_thaw_verified: true" in agent and "probe_cgroup_kill(&cgroup)" in agent and "kill_verified" in agent,
    "probe child cleanup has cgroup.kill and pidfd fallback": "abort_cgroup_kill_probe" in agent and "kill_and_reap(host_pid, pidfd)" in agent,
    "broker refuses readiness unless controllers, resource readback and lifecycle proofs pass": all(field in broker for field in ("required_controllers_present", "resource_limits_match", "memory_oom_group", "freeze_thaw_verified", "kill_verified", "pids_current_after_exit", "cleanup_completed")),
    "broker reuses namespace mapping without moving a non-Copy value": "probe_user_namespace(probe_mapping.clone())" in broker,
    "new regression tests cover malformed membership, dying descendants, hierarchy readback and mount views": all(name in cgroup for name in (
        "process_membership_read_fails_closed_on_malformed_pid_lines",
        "dying_descendants_block_reuse_until_kernel_teardown_finishes",
        "missing_or_malformed_dying_descendant_counter_fails_closed",
        "hierarchy_limit_readback_requires_exact_kernel_values",
        "resolves_membership_across_multiple_cgroup2_mount_views",
        "cgroup_membership_parser_rejects_missing_duplicate_and_unsafe_entries",
    )),
    "agent protocol does not expose a workload Run operation": "AgentOperation::Run" not in agent_protocol and "RunWorkload" not in agent_protocol,
    "cgroup kill/freeze authority stays inside privileged broker-agent boundary": "Delegated control-file authority" in read("docs/runtime/P09-cgroup-v2-resource-lifecycle.md") and "RawFd" not in agent_protocol and "OwnedFd" not in agent_protocol,
    "systemd template delegates only requested controllers": "Delegate=cpu io memory pids" in unit,
    "systemd broker remains separate and does not receive CAP_SYS_ADMIN": "User=root" in unit and "CapabilityBoundingSet=CAP_SETUID CAP_SETGID CAP_KILL" in unit,
    "systemd teardown kills broker service subtree until P10 moves workloads elsewhere": "KillMode=control-group" in unit,
    "live gate verifies the exact installed source unit and rejects drop-ins": all(token in live_gate for token in ("cmp -s \"$TEMPLATE\" \"$INSTALLED\"", "FragmentPath", "DropInPaths", "systemd-analyze verify")),
    "live gate validates root-owned environment and runtime binaries": all(token in live_gate for token in ("$ENV_FILE", "$BROKER", "$AGENT", "root-owned and not group/world writable")),
    "live gate refuses an active service and cleans up attempted starts": all(token in live_gate for token in ("refusing to disturb an already-active", "cleanup_live_probe", "start_attempted=1", "systemctl stop")),
    "live gate requires broker socket creation before success": '[[ -S "$SOCKET" ]]' in live_gate,
}

for label, condition in checks.items():
    check(condition, label)

for path in [
    "docs/runtime/P09-cgroup-v2-resource-lifecycle.md",
    "docs/runtime/P09-validation-report.md",
    "scripts/verify-runtime-p09.sh",
]:
    check((ROOT / path).is_file(), f"{path} exists")

print(f"PASS parsed {len(manifests)} Cargo manifests, {len(lock['package'])} lockfile packages, and {local_dependencies} local path dependencies")
print(f"PASS {len(checks)} P09 source invariants")
print("LIMITATION This is static source verification only; it does not compile Rust or exercise a live cgroup v2 hierarchy.")
