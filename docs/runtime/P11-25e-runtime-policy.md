# P11.25e — Frozen runtime policy and fail-closed Docker network enforcement

**Slice:** 25 / P11.25e  
**Baseline:** P11.25d deployment identity and step receipts  
**Decision:** Runtime resource/isolation policy is now part of schema-v3 deployment identity. Deployment dispatch remains disabled pending the saga/proxy/rollback integration.

## Implemented

- Added a secret-free `RemoteDeployRuntimePolicy` to `RemoteDeploySpec` schema v3. It freezes CPU quota (nanocores), memory limit (bytes), PID ceiling, network policy, port policy, user-namespace mode, and read-only-root setting into the canonical spec digest.
- Schema-v1 and schema-v2 specifications remain readable and retain canonical serialization when the schema-v3 policy extension is default/absent. New saga intents require schema v3.
- Host mounts are never serialized. A source app with configured host mounts remains blocked until recipient-bound path authorization exists.
- The worker reconstructs `AppRuntimeConfig` from the authenticated, digest-bound policy and passes it to `ContainerSpec.isolation`; it no longer constructs a remote deployment container with `isolation: None`.
- Runtime policy conversion repeats bounds on worker input. CPU, memory, PID limits and port allowlist shape are checked before runtime invocation. Schema-v3 worker steps reject the container's service port unless the frozen app `PortPolicy` explicitly allows it; the control plane records a preflight blocker for the same condition so no pull/create step should be scheduled.
- `NetworkPolicy::Egress` is explicitly rejected for Docker remote deployment until host firewall enforcement and readback are implemented. Docker bridge networks alone do not implement a CIDR/port allowlist.
- Docker app networks now use the full app UUID rather than a 32-bit UUID prefix. Networks carry exact managed/app labels. Reuse requires readback of matching labels and `Internal: true`.
- New network creation is followed by authoritative inspect/readback. Failure, incompatible ownership, missing `Internal` evidence, or a Docker daemon error is surfaced. The old fallback to Docker's unrestricted `bridge` network is removed.

## Compatibility and operations

The former `sov-<8-hex-prefix>` app network names are not adopted by the new full-UUID naming scheme. Existing containers keep their existing network attachment; new containers receive the new per-app network. Old networks are not automatically removed by this increment because ownership of a legacy prefix-only network cannot be safely inferred. An operator cleanup procedure must inspect those networks before removal.

The Docker adapter continues to reject `UsernsMode::Remap` unless the daemon-side remap profile can be proven; it does not silently degrade to host namespace. Runtime policy serialization is not itself proof that every engine capability is available. Deployment preflight must check the selected engine's capabilities before any effect.

## Deliberately not enabled

- `deploy.remote` still parks before external effects.
- The control-plane saga does not yet dispatch `deploy.image_pull`, `deploy.container_create`, `deploy.container_start`, or `deploy.health_verify` as a receipt-backed sequence.
- Egress allowlist enforcement, encrypted secret delivery, authorized host mounts, remote proxy activation, traffic probes, rollback and crash-safe cross-host recovery remain incomplete.
- Rust compilation, formatting, Rust tests and Clippy are not claimed in environments without the pinned Rust toolchain. Live Docker, mTLS and multi-host G3 tests remain required.

## Validation in this slice

- Added domain tests for schema-v3 policy round-trip, resource bounds, host mount rejection and egress fail-closed behavior.
- Added agent executor coverage proving the exact frozen CPU/memory/PID/network/ports/userns/read-only-root policy reaches `ContainerSpec.isolation`, and that a denied service port is rejected before a runtime operation.
- Added Docker network policy tests for exact app ownership labels, `Internal: true` readback, missing/incorrect evidence rejection, unsupported egress and full-identity names.
- Static P11 source verifier checks the worker policy mapping and the Docker no-fallback / readback contract.

The static source checks do not substitute for the unavailable Rust compiler or a live Docker network integration test.
