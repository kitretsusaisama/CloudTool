# P10.02–P10.09 — durable workload ownership increment

Validation evidence and phase-by-phase exit status: [P10-validation-report.md](P10-validation-report.md).

## Status

This increment implements substantial control-plane and host-agent foundations for P10.02–P10.08. It is **not production accepted**. P10.04 still lacks the actual tenant entrypoint `execve`/clone-and-release path, and P10.06 boot reconciliation is not wired into broker startup. The broker deliberately continues to start in P09 strict mode, which refuses persistent workload cgroups rather than guessing their ownership.

## P10.02 — host inventory and admission

- Migrations `0044_runtime_hosts_and_process_identity.sql` and `0047_runtime_assignment_guards.sql` store enrolled host identity, boot ID, status, architecture, agent version, capacity, controllers, capabilities, isolation classes, and constrained labels.
- Host registration is a persistence boundary, not authentication. Its caller must first authenticate the enrolled host identity (for example, pinned mTLS identity); an agent-supplied self-asserted report is not proof of enrollment.
- Host boot changes increment `host_generation`; capability/capacity refreshes are rechecked before new launches but do not pretend to be a new boot incarnation.
- Admission validates exact spec ownership and SHA-256, architecture, isolation class, cgroup/kernel capabilities, network/mount requirements, and bounded CPU/memory/PID capacity. It atomically reserves capacity and prevents silent cross-host movement while an assignment remains. SQLite triggers independently reject stale generations, over-capacity assignments and premature assignment release; the trigger path accounts for SQLite firing `BEFORE INSERT` during `ON CONFLICT DO UPDATE`.

## P10.03 — cgroup and process identity adoption

- P09 cgroup adoption derives `workload-<UUID-simple>` itself and verifies ownership, hierarchy shape, controller interfaces, no descendants, and exact resource-limit readback.
- Broker startup's reconciliation-capable cgroup manager accepts only UUIDs supplied by the durable registry; unknown cgroups fail closed. Default startup remains strict and rejects persistent workload cgroups.
- Host identity includes PID, `/proc/<pid>/stat` start time, boot ID, PID namespace inode, and unified cgroup membership. Verification opens a pidfd and rechecks the pidfd's kernel PID after procfs inspection.
- Agent inspection enumerates bounded cgroup process identities; more than 64 processes fails closed pending a paginated inspection protocol.

## P10.04 — write-ahead launch intent and placement boundary

- Migration `0045` adds a complete-or-absent durable launch attempt tuple; migration `0046` binds the attempt to the host boot ID.
- `prepare_runtime_launch` requires current owner/fence, workload generation, active host incarnation, fresh heartbeat, assignment generation, valid spec digest, current capability support, exact resource reservation, and host capacity.
- Launch attempts are idempotent. A successor may reissue the same in-flight attempt under a newer fence; it cannot mint a second attempt while the old one remains unresolved.
- `record_runtime_process_identity` commits the PID/start-time/boot/PID-namespace tuple only for the exact attempt, current host boot, lease fence and assignment.
- **Not implemented:** the dedicated agent still has no production tenant workload entrypoint execution path using `clone3(CLONE_INTO_CGROUP)` followed by the reviewed namespace/rootfs setup and `execve`. `EnsureWorkloadCgroup` prepares/adopts a cgroup; it does not launch the image.

## P10.05 — stop and lifecycle primitives

- A `RuntimeStopPermit` requires durable stopped intent, current assignment, active/draining host, current unexpired fence, and exact resource identity.
- Agent `StopWorkloadCgroup` adopts the exact cgroup, invokes `cgroup.kill`, and returns success only after `populated=0` and `pids.current=0`.
- The registry accepts `Stopped` only when desired state is stopped, and `Failed` only while desired state remains running. Assignment release is allowed only after a terminal empty observation.

## P10.06 — boot recovery and restart decisions

- The pure recovery planner distinguishes verified process identity, previous-boot identity, an in-flight launch, verified PID absence, and unexpected/unregistered cgroup processes.
- A previous-boot launch attempt is cleared and fenced even when no PID tuple was committed. Desired-stopped workloads remain stopped after reboot.
- Unknown processes inside the workload cgroup quarantine the workload; procfs access errors are not treated as PID absence.
- Restart policy is evaluated after the first launch attempt, uses a bounded deterministic exponential delay, and persists retry deadlines/counters. An unresolved `Creating` attempt must be inspected before a successor launch.
- **Not wired:** broker startup does not yet open the SQLite registry, resolve authenticated host enrollment, load assigned workload IDs, call `open_for_current_process_reconciliation`, and run the host recovery loop. This cannot be safely enabled until host identity enrollment and the production launch supervisor are integrated.

## P10.07 — regression coverage

Tests cover host capacity admission, capability mismatch, stale heartbeat/draining rejection, cross-host assignment refusal, host boot fencing, idempotent launch attempt issuance, successor fencing, process identity commit, stopped-intent handling, reboot during `Running` and reboot during `Creating`, plus restart planner decisions for missing and unregistered processes.

## P10.08 — failure-injection matrix

The companion `P10-failure-injection-matrix.md` defines reproducible fault points and required fail-closed results. Unit/integration cases are authored, but multi-process chaos, power-loss, real systemd delegation and Linux kernel cgroup qualification remain unexecuted until run in a disposable VM with the pinned Rust toolchain.

## P10.09 — acceptance gate

`scripts/verify-runtime-p10.sh` runs P10 static and SQLite migration checks, formatting, full workspace compilation, tests, and Clippy. The optional live gate invokes the hardened P09 systemd/cgroup qualification. A passing static/SQLite check is not a production acceptance signal. Final acceptance additionally requires:

1. Full pinned-toolchain `cargo fmt`, `cargo check`, `cargo test`, and Clippy with warnings denied.
2. Live systemd delegated cgroup-v2 tests for adoption, clone-into-cgroup, process identity, kill/empty confirmation, teardown and broker restart.
3. Fault injection across broker/agent kills at each durable-intent and process-observation boundary.
4. Evidence that the same durable database is shared with the real control plane and that host enrollment is authenticated.
5. A production workload supervisor which performs real entrypoint execution and boot reconciliation before public Run/Start is enabled.

## Deliberate non-goals

This increment does not provide multi-host consensus, distributed shared-database semantics, a scheduler, network/volume provisioning, OCI entrypoint execution, guest VM isolation, or production SLO evidence. SQLite is a single-host transactional registry; it must not be represented as a multi-host authoritative database.
