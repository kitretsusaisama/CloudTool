# P10 validation report — P10.02–P10.09 integrated increment

## Implemented in this source increment

- Storage-level assignment triggers (migration `0047`) independently enforce active/current host generation, current running workload generation, CPU/memory/PID capacity ceilings, and terminal-empty conditions before assignment release.
- Host inventory and admission data model: enrolled identity fingerprint, boot ID, host generation, capacity, controllers, capabilities, isolation classes, labels, heartbeat and host state.
- Admission: strict workload/spec ownership and digest validation, architecture/isolation/capability requirements, bounded resource reservations, fresh-host checks and no silent cross-host assignment migration.
- Cgroup adoption: canonical `workload-<UUID-simple>` naming, descriptor-relative open, root ownership/domain/interface checks, no-descendant requirement, and exact kernel resource-limit readback.
- Process identity: host PID, proc start time, boot ID, PID namespace inode, unified cgroup membership and pidfd-bound verification.
- Launch intent: complete-or-absent write-ahead attempt tuple, bound to workload generation, fencing token, host generation and host boot identity.
- Lifecycle primitives: launch commit under the exact attempt/fence, empty-cgroup-proof-gated abort, stop permit requiring stopped desired state, cgroup.kill plus kernel empty readback, and guarded assignment release.
- Recovery: pure restart planner, unknown-process quarantine, ENOENT-vs-mismatch distinction, inspection-first treatment of `Creating`, bounded restart delay, and reboot invalidation of pre-boot launch attempts even when no PID was committed.
- Evidence: host-admission/recovery tests, 16-case FI matrix, P09/P10 static checks, SQLite migration/transition exercise, and a strict aggregate verification script.

## Executed checks

- P09 static source verifier: **49 invariants passed**.
- P10 static source verifier: **50 invariants passed**.
- SQLite migration/transition exercise: **all five migrations passed**; launch-attempt tuple integrity, fenced abort, `Creating` reboot invalidation, stopped-intent preservation and process-identity tuple integrity passed.
- Shell syntax validation: passed.
- Python bytecode compilation for validation scripts: passed.
- ZIP integrity is checked separately after packaging.

## Not executed / hard blockers

- `cargo fmt`, `cargo check`, `cargo test`, and Clippy were not executed: `cargo`, `rustc`, and `rustfmt` are not installed in this environment. Rust compilation and all Rust integration tests therefore remain unverified.
- Live delegated cgroup-v2/systemd qualification was not executed. Earlier environment inspection showed a read-only cgroup mount and no `CAP_SYS_ADMIN`.
- FI-01–FI-16 are an acceptance matrix, not evidence that the chaos tests have run. No power-loss, two-worker race, agent-kill, or broker-restart matrix was executed here.

## Phase-by-phase truth

| Phase | Delivered | Still required |
|---|---|---|
| P10.02 Host assignment/admission | Durable host records, capacity reservation, capability checks, host-generation fencing | Authenticated enrollment/mTLS transport wired to the actual control plane; operational scheduler and concurrent Rust tests |
| P10.03 Secure adoption | Registry allowlist boundary, UUID cgroup adoption, limit readback, process identity/pidfd primitives | Wire the registry-to-broker-to-agent recovery path; verify exact process membership in live Linux qualification |
| P10.04 Placement | Write-ahead attempt, exact cgroup ensure/adopt protocol, fenced process identity commit | Actual tenant child creation, namespace/rootfs/network setup and `execve`; no production Run operation |
| P10.05 Stop/lifecycle | Stop permit, cgroup.kill, empty readback and assignment-release guards | Broker supervisor integration and live process lifecycle tests |
| P10.06 Crash recovery | Boot-bound attempt identity, fenced clearing, pure planner and regression scenarios | Recovery loop wired into broker startup; persisted observations and retry worker integration |
| P10.07 Regression tests | Test cases authored for admission, stale fences, reboot, launch abort and recovery decisions | Run the complete Rust test suite with pinned toolchain |
| P10.08 Failure injection | FI-01–FI-16 matrix and required stop conditions documented | Execute on disposable systemd/cgroup-v2 Linux VM and archive evidence |
| P10.09 Acceptance | Aggregate gate script and exit criteria | Pinned-toolchain build/tests/Clippy, live kernel tests, full FI matrix, security review and signed acceptance |

## Operational safety decision

**Do not enable public tenant workload launch or automatic workload recovery from this increment.** The agent protocol intentionally provides cgroup inspection/preparation/stop primitives but no tenant entrypoint execution operation. Broker startup remains in P09 strict mode and does not yet hydrate assigned workload IDs from the authoritative registry. The local SQLite registry is not multi-host consensus and must not be represented as a distributed control-plane database.

P10 is still open. Passing static and SQLite checks is useful evidence, but is not production acceptance.
