# P09 validation report

## Implemented validation surface

P09 adds source tests for:

- cgroup v2 controller enablement and resource control writes;
- memory, CPU, PID, I/O and PSI parsing, including missing required counters, malformed/duplicate fields, invalid pressure values and unsupported PSI fields; optional kernel-specific counters retain explicit absence rather than becoming zero;
- cgroup membership reads that reject malformed and zero PID entries instead of reporting a false non-membership result;
- teardown refusal while visible or dying descendants remain, including missing, malformed and duplicate `nr_dying_descendants` evidence;
- exact readback of `cgroup.max.depth=1` and `cgroup.max.descendants=4096` before the workloads subtree is admitted;
- process cgroup path resolution across multiple visible cgroup2 mounts, including rejection of missing, duplicate and unsafe membership entries;
- resource limits rejected before cgroup creation, including API/manager parity for CPU quota and memory.high ceilings;
- trusted block-device validation and duplicate rejection;
- non-default I/O weight rejection when the `io` controller is unavailable;
- domain-cgroup admission and threaded-cgroup rejection;
- empty `probe-*` cgroup cleanup;
- populated probe cgroup refusal;
- refusal to delete or adopt an existing `workload-*` cgroup, with no public P09 API for reopening persistent workload cgroups;
- agent protocol and strict operation dispatch, with no raw cgroup FD types in protocol DTOs;
- static guard for the delegated authority carried by cgroup.freeze/cgroup.kill controls;
- cgroup membership before execution-gate release;
- freeze/thaw state readback;
- cgroup.kill, pidfd observation and direct-child reaping.

The agent's broker-startup qualification runs these kernel-facing checks as one short-lived operation before the broker opens its public Unix socket. Broker readiness additionally asserts the required CPU/memory/PID controllers, configured memory/swap/CPU/PID readback, clone-time placement, freezer state, `cgroup.kill`, zero remaining tasks and completed cgroup removal. The mapping passed to the first namespace probe is cloned so the same non-`Copy` mapping can be used for the cgroup lifecycle probe.

## Static, toolchain-independent checks

Run:

```sh
python3 scripts/verify-runtime-p09-static.py
bash -n scripts/verify-runtime-p09.sh
python3 -m py_compile scripts/verify-runtime-p09-static.py
```

These checks parse Cargo manifests and Cargo.lock, resolve local path dependencies, and inspect source invariants. They do not parse Rust syntax or replace compiler/test execution.

## Compiler and unit-test gate

On the pinned Linux Rust build worker:

```sh
scripts/verify-runtime-p09.sh
```

The script runs formatting, crate compilation, unit tests and Clippy for the runtime API, cgroup manager, host support, agent and broker.

## Live Linux/systemd gate

Run only in a disposable VM with a unified cgroup v2 hierarchy and a delegated systemd service. Install the broker and agent binaries beside each other, provision `/etc/sovereign/runtime-broker.env`, install the service template, and run:

```sh
systemd-analyze verify /etc/systemd/system/sovereign-runtime-broker.service
systemctl daemon-reload
systemctl start sovereign-runtime-broker.service
systemctl is-active --quiet sovereign-runtime-broker.service
journalctl -u sovereign-runtime-broker.service -b --no-pager
systemctl stop sovereign-runtime-broker.service
```

The live script requires the installed unit to match the repository template byte-for-byte, rejects systemd drop-in overrides, verifies the root-owned environment file and broker/agent binaries, refuses to disturb an already-active service, and stops any service whose startup it attempted. It also requires the broker Unix socket to exist before qualification succeeds. A successful startup log must show the namespace probe and cgroup probe, including controllers, `oom-group=true`, `freeze-thaw=true`, `kill=true`, `cleanup=true`. The service must fail closed if any required controller or lifecycle interface is absent.

The current execution environment has no `cargo`, `rustc` or `rustfmt`. Its cgroup v2 mount is read-only in this namespace and the effective capability set lacks `CAP_SYS_ADMIN`. Therefore Rust formatting, compilation, unit tests, Clippy and live broker startup are **not run and not claimed as passed** here. Static checks do not prove Rust type correctness or kernel behavior; the compiler and delegated-VM gates remain mandatory.

## Qualification caveats

- P09 is a disposable probe, not an application workload launcher.
- The service unit is a source template; installer/package integration is not yet complete.
- No persisted `workload-*` cgroup may be silently removed or adopted. The next Cloud-owned state reconciler must be implemented before persistent workloads are enabled.
