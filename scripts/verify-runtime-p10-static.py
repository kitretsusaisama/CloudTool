#!/usr/bin/env python3
"""Fail-closed static invariants for the P10.02–P10.09 implementation slice."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CHECKS = [
    ("P10 durable workload migration", "crates/sovereign-storage-sqlite/migrations/0043_runtime_workload.sql", "CREATE TABLE runtime_workload"),
    ("P10 host inventory migration", "crates/sovereign-storage-sqlite/migrations/0044_runtime_hosts_and_process_identity.sql", "CREATE TABLE runtime_host"),
    ("P10 database assignment guards", "crates/sovereign-storage-sqlite/migrations/0047_runtime_assignment_guards.sql", "runtime_assignment_insert_guard"),
    ("P10 database blocks premature assignment release", "crates/sovereign-storage-sqlite/migrations/0047_runtime_assignment_guards.sql", "assignment cannot be released before terminal empty observation"),
    ("P10 storage capacity guard covers CPU/memory/PIDs", "crates/sovereign-storage-sqlite/migrations/0047_runtime_assignment_guards.sql", "host PID reservation capacity exceeded"),
    ("P10 storage guard enforces host/workload generations", "crates/sovereign-storage-sqlite/migrations/0047_runtime_assignment_guards.sql", "assignment workload generation is stale or workload is not admissible"),
    ("P10 assignment capacity reservation", "crates/sovereign-storage-sqlite/migrations/0044_runtime_hosts_and_process_identity.sql", "CREATE TABLE runtime_workload_assignment"),
    ("P10 durable launch attempt migration", "crates/sovereign-storage-sqlite/migrations/0045_runtime_launch_intents.sql", "launch_attempt_fence"),
    ("P10 launch attempt bound to host boot", "crates/sovereign-storage-sqlite/migrations/0046_runtime_launch_boot_identity.sql", "launch_attempt_boot_id"),
    ("launch attempt tuple all-or-nothing", "crates/sovereign-storage-sqlite/migrations/0046_runtime_launch_boot_identity.sql", "runtime launch intent must be complete or absent"),
    ("process identity tuple all-or-nothing", "crates/sovereign-storage-sqlite/migrations/0045_runtime_launch_intents.sql", "runtime process identity must be complete or absent"),
    ("desired state CAS", "crates/sovereign-storage-sqlite/src/workload_registry.rs", "WHERE workload_id=? AND generation=?"),
    ("new desired intent revokes lease and fence", "crates/sovereign-storage-sqlite/src/workload_registry.rs", "fencing_token=fencing_token+1,restart_count=0"),
    ("restart cannot erase unresolved launch attempt", "crates/sovereign-storage-sqlite/src/workload_registry.rs", "runtime_pid IS NULL AND launch_attempt_id IS NULL"),
    ("host identity is authenticated by caller boundary", "crates/sovereign-storage-sqlite/src/host_registry.rs", "caller has authenticated its enrolled key"),
    ("admission validates spec digest", "crates/sovereign-storage-sqlite/src/host_registry.rs", "persisted workload specification digest mismatch"),
    ("admission has no silent cross-host migration", "crates/sovereign-storage-sqlite/src/host_registry.rs", "Never silently migrate a workload"),
    ("host capability compatibility checked", "crates/sovereign-storage-sqlite/src/host_registry.rs", "host_supports_workload(&host, &spec)"),
    ("host resource reservations rechecked before launch", "crates/sovereign-storage-sqlite/src/host_registry.rs", "required_cpu"),
    ("launch attempt is write-ahead persisted", "crates/sovereign-storage-sqlite/src/host_registry.rs", "pub async fn prepare_runtime_launch"),
    ("launch attempt includes boot identity", "crates/sovereign-storage-sqlite/src/host_registry.rs", "launch_attempt_boot_id=?"),
    ("process identity is attempt and host fenced", "crates/sovereign-storage-sqlite/src/host_registry.rs", "launch_attempt_boot_id=?"),
    ("abort requires empty cgroup evidence", "crates/sovereign-storage-sqlite/src/host_registry.rs", "cannot abort launch without verified empty workload cgroup"),
    ("aborted attempt has host boot fence", "crates/sovereign-storage-sqlite/src/host_registry.rs", "pub async fn abort_runtime_launch_attempt"),
    ("stop authorization requires stopped intent", "crates/sovereign-storage-sqlite/src/host_registry.rs", "pub async fn prepare_runtime_stop"),
    ("process stop cannot contradict desired intent", "crates/sovereign-storage-sqlite/src/host_registry.rs", "WHERE workload_id=? AND desired_state=? AND lease_owner=?"),
    ("reboot clears in-flight attempts without PID", "crates/sovereign-storage-sqlite/src/host_registry.rs", "launch_attempt_boot_id IS NOT NULL AND launch_attempt_boot_id<>?"),
    ("stopped intent stays stopped on reboot", "crates/sovereign-storage-sqlite/src/host_registry.rs", "CASE WHEN desired_state='stopped' THEN 'stopped' ELSE 'orphaned' END"),
    ("process identity uses start time", "crates/sovereign-runtime-host/src/process_identity.rs", "parse_proc_stat_start_time"),
    ("process identity uses PID namespace inode", "crates/sovereign-runtime-host/src/process_identity.rs", "pid_namespace_inode"),
    ("process adoption verifies cgroup membership", "crates/sovereign-runtime-host/src/process_identity.rs", "actual.cgroup_path.rsplit"),
    ("signal handle is pidfd, not numeric PID", "crates/sovereign-runtime-host/src/process_identity.rs", "open_verified_process"),
    ("recovery distinguishes ENOENT from identity mismatch", "crates/sovereign-runtime-host/src/recovery.rs", "process_missing"),
    ("recovery quarantines unknown cgroup processes", "crates/sovereign-runtime-host/src/recovery.rs", "unregistered_process_present"),
    ("Creating requires a durable attempt", "crates/sovereign-runtime-host/src/recovery.rs", "launch_attempt_present"),
    ("first launch not blocked by Never restart policy", "crates/sovereign-runtime-host/src/recovery.rs", "StartInitialProcess"),
    ("agent exact cgroup adoption operation", "crates/sovereign-runtime-agent/src/executor.rs", "cgroups.adopt_workload(workload_id, limits, &[])"),
    ("agent stop uses cgroup.kill", "crates/sovereign-runtime-agent/src/executor.rs", "cgroup.kill"),
    ("agent verifies empty cgroup after stop", "crates/sovereign-runtime-agent/src/executor.rs", "snapshot.pids_current != 0"),
    ("cgroup pid enumeration fails closed", "crates/sovereign-runtime-cgroup/src/manager.rs", "parse_cgroup_process_ids"),
    ("boot reconciliation cgroup allowlist API", "crates/sovereign-runtime-cgroup/src/manager.rs", "open_for_current_process_reconciliation"),
    ("P10 host admission tests", "crates/sovereign-storage-sqlite/tests/runtime_host_admission.rs", "admission_reserves_resources_atomically_and_refuses_overcommit"),
    ("P10 SQLite exercise tests over-reservation and generation guards", "scripts/verify-runtime-p10-sqlite.py", "storage trigger prevents CPU over-reservation"),
    ("P10 SQLite exercise protects conflict-upsert accounting", "scripts/verify-runtime-p10-sqlite.py", "assignment upsert does not double-count its previous reservation"),
    ("P10 interrupted launch test", "crates/sovereign-storage-sqlite/tests/runtime_host_admission.rs", "interrupted_launch_can_only_be_aborted_after_agent_proves_empty_cgroup"),
    ("P10 reboot during Creating test", "crates/sovereign-storage-sqlite/tests/runtime_host_admission.rs", "reboot_during_creating_invalidates_the_pre_boot_launch_attempt"),
    ("P10 successor fence test", "crates/sovereign-storage-sqlite/tests/runtime_host_admission.rs", "a_successor_must_reissue_the_same_inflight_attempt_before_commit"),
    ("P10 recovery evidence tests", "crates/sovereign-runtime-host/src/recovery.rs", "unregistered_process_in_workload_cgroup_is_quarantined"),
    ("P10 FI matrix exists", "docs/runtime/P10-failure-injection-matrix.md", "FI-16"),
    ("P10 acceptance script checks compiler", "scripts/verify-runtime-p10.sh", "cargo check --workspace --all-targets"),
    ("P10 status does not claim production ready", "docs/runtime/P10-02-to-09-implementation.md", "not production accepted"),
]

failed = []
for label, relative, needle in CHECKS:
    path = ROOT / relative
    if not path.is_file():
        print(f"FAIL {label}: missing {relative}")
        failed.append(label)
        continue
    if needle not in path.read_text():
        print(f"FAIL {label}: invariant not found")
        failed.append(label)
    else:
        print(f"PASS {label}")

if failed:
    raise SystemExit(f"{len(failed)} P10 static invariants failed: {', '.join(failed)}")
print(f"PASS {len(CHECKS)} P10 static invariants")
