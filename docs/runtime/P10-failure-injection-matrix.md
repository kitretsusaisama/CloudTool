# P10 failure-injection matrix

The expected response is fail-closed. These scenarios are acceptance requirements; source-level unit tests and SQLite exercises do not substitute for running them on Linux.

| ID | Fault point | Injection | Required durable/runtime result |
|---|---|---|---|
| FI-01 | Before admission transaction commit | Kill control-plane worker during reservation | No partial assignment; capacity totals unchanged |
| FI-02 | After assignment commit, before cgroup create | Kill broker | Desired intent and reservation remain; next owner acquires a higher fence |
| FI-03 | After `Creating` + attempt commit, before cgroup create | Kill broker/agent | Attempt is inspected; no blind duplicate launch |
| FI-04 | After cgroup create, before child placement | Kill agent | Cgroup is adopted by exact UUID and limit readback; empty cgroup is reused or safely aborted |
| FI-05 | After clone/placement, before process identity commit | Kill broker | Cgroup enumeration discovers the process; exact PID/start/boot/PIDns/cgroup proof is required before commit |
| FI-06 | After process identity commit, before response | Drop IPC response | Successor verifies and adopts the same process; no second clone |
| FI-07 | During PID exit/reuse | Reap process and rapidly reuse numeric PID | pidfd/start-time/boot/PIDns/cgroup mismatch blocks adoption or signalling |
| FI-08 | During stop | Kill agent after `cgroup.kill` | No `Stopped` observation until fresh agent evidence reports empty subtree |
| FI-09 | During lease takeover | Pause old worker past lease expiry, claim from new worker | Old fencing token cannot commit identity, observed state, abort, or release successor lease |
| FI-10 | Host reboot during `Running` | Reboot between process creation and observation | Old boot identity cleared and fenced; desired state drives restart policy |
| FI-11 | Host reboot during `Creating` | Reboot after launch attempt but before PID record | `launch_attempt_boot_id` detects pre-boot attempt; attempt cleared and fenced |
| FI-12 | Capability/capacity drift | Change host report after assignment | New launch is refused until re-admission; no stale capability assumption |
| FI-13 | Rogue process in workload cgroup | Place unregistered process in exact cgroup | Recovery quarantines; it is not adopted as the workload |
| FI-14 | Corrupt cgroup readback | Alter limit files or process list | Adoption fails; no process execution or destructive cleanup |
| FI-15 | Duplicate control-plane request | Replay same workload/generation/spec | Exact same immutable input is idempotent; conflicting UUID reuse is rejected |
| FI-16 | SQLite write contention/crash | Run two reconcilers and interrupt one transaction | One lease/fence wins; rollback leaves no partial record |

## Test evidence format

For each executed scenario record: kernel release, cgroup mount/delegation topology, systemd version/unit hash, broker and agent build hashes, DB migration version, injected fault, expected result, observed result, relevant journal excerpt, and resulting workload/assignment/fence rows. Redact host identity fingerprints and workload secret references.

## Stop conditions

Stop the qualification immediately if any stale reconciler can write after a successor fence, if a process is adopted based on PID alone, if a cgroup is removed while populated, if `Creating` triggers a blind duplicate launch, if a stale cgroup is silently claimed, or if a stopped workload is restarted after reboot.
