# P11.25b — Typed remote deployment worker steps

**Increment:** Slice 22  
**Date:** 2026-11-22  
**Status:** Source implementation and static/SQLite gates pass; Rust qualification pending.  
**Production status:** Not production-qualified; control-plane dispatch remains disabled.

## Scope

P11.25b implements four typed worker operations behind the existing fenced agent-command delivery path:

- `deploy.image_pull`
- `deploy.container_create`
- `deploy.container_start`
- `deploy.health_verify`

The generic `deploy.remote` command remains unsupported. `RemoteDeployHandler` continues to persist deployment/saga intent and park before agent-side effects. No production deployment or public traffic promotion is enabled by this increment.

## Security and correctness contract

Every typed operation uses a strict parameter schema that rejects unknown fields. The worker validates the `RemoteDeploySpec`, recomputes its canonical SHA-256, and requires the command's server ID and fencing token to match the spec before any runtime call.

Image pull is bounded. The worker accepts only a repository-qualified OCI SHA-256 result, requires the resolved repository to match the requested repository, and will not silently change an explicitly requested immutable digest. A mutable tag may be resolved only if the runtime returns a digest pin; a runtime that cannot provide one fails the step.

Container create derives the canonical container name from app/deployment UUIDs. It attaches reserved labels for managed status, app, deployment, server, fencing token, canonical spec digest and pinned image. The runtime receives an ephemeral host port request; after creation the worker inspects the container and requires the returned runtime ID, canonical name, exact image, all ownership labels, exact created state, and one nonzero loopback host binding for the configured application port. Extra, missing, wildcard or public bindings fail closed.

Before create, the worker inspects the canonical name. It may adopt only a container whose complete identity and ownership labels match this deployment and whose state is `created` or `running`. This makes a repeated create safe after a lost acknowledgement, including a replay after a later start step. A foreign container or an exited/unknown container is never adopted.

Start is permitted only from `created`, uses the exact inspected runtime ID, then re-inspects by canonical name and requires the same ID, image, labels, loopback binding, `running` state and unchanged restart count. A container already `running` is treated as an idempotent start receipt only after the same exact identity checks.

Health verification requires the exact container to be running before the probe. The health probe is bounded by the deployment spec timeout and uses the requested internal port/path. The worker re-inspects afterward and requires the same ID, `running` state, unchanged restart count and unchanged host binding before emitting a receipt.

All runtime calls in these deploy handlers have explicit deadlines. A timeout following create or start is an ambiguous outcome, not proof that no effect occurred; a retry must inspect the canonical workload identity. Receipts include a schema version, step, app, deployment, server, fencing token, spec digest and the relevant runtime observations.

## Deliberate limitations

This increment supplies isolated worker primitives, not the control-plane deployment workflow. The control plane does not yet enqueue these step commands, persist their returned receipts into the deployment saga, or reconcile every acknowledgement-loss boundary after a worker restart. Result JSON is currently the agent-command acknowledgement payload; it is not yet a separately persisted, append-only saga effect record.

The deployment intent does not yet carry an authoritative caller-approved runtime resource profile (CPU, memory, PID ceiling, read-only root and app network/port policy). The create handler currently does not install such a profile. This is a production dispatch blocker, not an acceptable long-term default. The next control-plane integration must resolve and bind a validated profile to the deployment spec and enforce it again at the agent.

Secrets, environment values, mounts, arbitrary command execution, proxy activation and route promotion are not added. The remote proxy gateway/mTLS endpoint, prepare/commit/readback protocol, external reachability probes, verified rollback/compensation and multi-host recovery remain separate P11 work. No live Docker/Podman daemon, real registry, real remote agent or proxy was exercised in this environment.

## Validation evidence

| Gate | Result |
|---|---:|
| P09 static invariants | 49 passed |
| P10 static invariants | 51 passed |
| P11 static invariants | 113 passed |
| P11 deployment-saga source contracts | 25 passed |
| P11 remote-upstream source contracts | 73 passed |
| P11 proxy-ownership source contracts | 35 passed |
| P11.24 runtime-observation source contracts | 16 passed |
| P11.25a step-command source contracts | 15 passed |
| P11.25b worker-deploy source contracts | 27 passed |
| SQLite migration/failure-boundary exercises | Passed; all 44 migrations applied sequentially |
| Python verifier bytecode compilation | Passed |
| Shell syntax checks | Passed |
| Rust unit/integration tests, formatting, compilation and Clippy | Not run: `cargo`, `rustc` and `rustfmt` are unavailable |

The full `scripts/verify-runtime-p11.sh` gate ran all available static, Python and SQLite checks, then exited at the explicit Rust toolchain prerequisite with exit code 127 (`cargo is required`). This is recorded in the attached validation log. Static contracts are not Rust compilation and do not establish live runtime behavior.

## Next required increment

P11.25c must connect the typed steps to a durable control-plane dispatcher. It must enqueue exactly one immutable command per step under the job fence; wait for a terminal acknowledgement; validate the result schema, app/deployment/server/fence/spec hash and exact runtime observations; persist an append-only saga effect receipt transactionally with the phase advance; and inspect/reconcile ambiguous create/start outcomes before any retry. It must also bind a validated runtime resource profile into the authoritative deployment contract. Only then should proxy mTLS gateway and remote route activation proceed.

**Verdict:** P11.25b implements typed worker-side pull/create/start/health primitives and passes the available static/SQLite checks. It is not compiled here, not live-runtime-tested, not dispatched by the control plane, and not production-qualified. P11 remains incomplete.
