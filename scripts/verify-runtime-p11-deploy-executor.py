#!/usr/bin/env python3
"""Static P11.25 contracts for typed remote deployment worker steps and P11.25e runtime-policy enforcement."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks = [
    ("typed image-pull step kind", "crates/sovereign-core/src/domain/agent_command.rs", "DEPLOY_IMAGE_PULL: &str = \"deploy.image_pull\""),
    ("typed container-create step kind", "crates/sovereign-core/src/domain/agent_command.rs", "DEPLOY_CONTAINER_CREATE: &str = \"deploy.container_create\""),
    ("typed container-start step kind", "crates/sovereign-core/src/domain/agent_command.rs", "DEPLOY_CONTAINER_START: &str = \"deploy.container_start\""),
    ("typed health-verification step kind", "crates/sovereign-core/src/domain/agent_command.rs", "DEPLOY_HEALTH_VERIFY: &str = \"deploy.health_verify\""),
    ("strict deployment command parameter schemas", "crates/sovereign/src/agent_executor.rs", "#[serde(deny_unknown_fields)]\nstruct DeployImagePullParams"),
    ("canonical deployment spec digest verified", "crates/sovereign/src/agent_executor.rs", "context.spec_sha256 != expected_digest"),
    ("command server binds to spec while job fence remains attempt-scoped", "crates/sovereign/src/agent_executor.rs", "remote deployment spec does not match its authenticated server and fence envelope"),
    ("schema-v2/v3 deployment identity is independent of job fencing token", "crates/sovereign/src/agent_executor.rs", "matches!(context.spec.schema_version, 2 | 3)\n        && context.spec.deployment_fence >= 1 && context.spec.fencing_token == 0"),
    ("new remote deployment intent uses schema-v3 runtime policy", "crates/sovereign/src/daemon_jobs.rs", "schema_version: 3,\n            app_id: app.id"),
    ("remote container creation applies immutable CPU/memory/PID/network/userns/rootfs policy", "crates/sovereign/src/agent_executor.rs", "isolation: Some(spec.runtime_policy.to_app_runtime_config()"),
    ("runtime policy is included in immutable deployment spec digest", "crates/sovereign-core/src/domain/remote_deployment.rs", "pub runtime_policy: RemoteDeployRuntimePolicy"),
    ("schema-v3 worker rejects container ports outside the frozen app allowlist before effects", "crates/sovereign/src/agent_executor.rs", "context.spec.schema_version >= 3\n        && !context.spec.runtime_policy.ports.is_port_allowed(context.spec.container_port)"),
    ("control-plane preflight blocks a deployment port not authorized by app policy", "crates/sovereign/src/daemon_jobs.rs", "deployment_container_port_not_allowed_by_app_policy"),
    ("worker port-policy rejection has a no-runtime-effect regression test", "crates/sovereign/src/agent_executor.rs", "deploy_create_rejects_port_outside_runtime_allowlist_before_runtime_effects"),
    ("remote deploy policy rejects unenforced egress allowlists", "crates/sovereign-core/src/domain/remote_deployment.rs", "remote deployment cannot apply egress allowlists until host firewall enforcement and readback are available"),
    ("Docker network refuses unsupported egress policy", "crates/sovereign-runtime-docker/src/network.rs", "Docker egress allowlists require host firewall enforcement and readback; refusing broad network access"),
    ("Docker isolated network requires internal readback", "crates/sovereign-runtime-docker/src/network.rs", "internal == Some(true)"),
    ("Docker network ownership is bound to exact app identity", "crates/sovereign-runtime-docker/src/network.rs", "NETWORK_APP_LABEL"),
    ("Docker network name uses full app identity", "crates/sovereign-runtime-docker/src/network.rs", 'format!("sov-{app_id}")'),
    ("Docker network creation performs authoritative post-create inspection", "crates/sovereign-runtime-docker/src/network.rs", "Docker created app network '{name}' but authoritative readback failed"),
    ("Docker runtime never falls back to unrestricted default bridge", "crates/sovereign-runtime-docker/src/network.rs", "never falls back to Docker's unrestricted bridge"),
    ("Docker network policy regression tests cover ownership and internal state", "crates/sovereign-runtime-docker/src/network.rs", "isolated_network_requires_internal_readback_and_exact_ownership"),
    ("remote runtime policy rejects unbounded resource values", "crates/sovereign-core/src/domain/remote_deployment.rs", "value > 1_000_000_000_000"),
    ("image result must be repository-qualified sha256 pin", "crates/sovereign/src/agent_executor.rs", "deployment image must be pinned to a repository-qualified sha256 digest"),
    ("resolved image repository must match requested repository", "crates/sovereign/src/agent_executor.rs", "runtime resolved the deployment image to a different repository"),
    ("immutable requested image digest cannot be rebased", "crates/sovereign/src/agent_executor.rs", "runtime returned a different digest than the requested immutable image"),
    ("deployment ownership labels include immutable deployment fence", "crates/sovereign/src/agent_executor.rs", "io.sovereign.deployment-fence"),
    ("legacy ownership label remains readable for schema v1", "crates/sovereign/src/agent_executor.rs", "io.sovereign.fencing-token"),
    ("container identity is verified against canonical name and exact image", "crates/sovereign/src/agent_executor.rs", "runtime container identity does not match the requested deployment"),
    ("container must expose exactly one published port", "crates/sovereign/src/agent_executor.rs", "runtime container has unexpected or missing published ports"),
    ("published host endpoint must be nonzero loopback", "crates/sovereign/src/agent_executor.rs", "runtime container host binding is not a nonzero loopback endpoint"),
    ("container create uses an ephemeral host port", "crates/sovereign/src/agent_executor.rs", "host_port: None,"),
    ("container create preflights canonical-name ownership", "crates/sovereign/src/agent_executor.rs", "inspect canonical deployment container before create"),
    ("container create verifies returned runtime ID by readback", "crates/sovereign/src/agent_executor.rs", "runtime create readback does not match the returned created container"),
    ("container start only permits Created state", "crates/sovereign/src/agent_executor.rs", "deployment container is not in the created state required for start"),
    ("container start verifies exact ID and Running state", "crates/sovereign/src/agent_executor.rs", "deployment container start readback does not match the exact pre-start identity"),
    ("health probe is wrapped in an independent timeout", "crates/sovereign/src/agent_executor.rs", "runtime.healthcheck(&before.id, spec.container_port, &spec.health_path, timeout),\n        timeout,"),
    ("health probe re-reads exact identity and restart count", "crates/sovereign/src/agent_executor.rs", "after.restart_count != before.restart_count || after_host_port != host_port"),
    ("runtime operations have explicit bounded deadline helper", "crates/sovereign/src/agent_executor.rs", "async fn bounded_runtime<T, E, F>("),
    ("receipts are bound to step, server, fence and spec hash", "crates/sovereign/src/agent_executor.rs", "\"receipt_schema_version\": 1,\n        \"step\": agent_command_kind::DEPLOY_HEALTH_VERIFY"),
    ("existing running container adoption is idempotent", "crates/sovereign/src/agent_executor.rs", "deploy_create_retry_adopts_the_exact_already_running_container"),
    ("timeout path has regression test", "crates/sovereign/src/agent_executor.rs", "bounded_runtime_returns_timeout_for_a_stalled_operation"),
    ("ambiguous create outcome instructs inspection before retry", "crates/sovereign/src/agent_executor.rs", "runtime container create (outcome may be ambiguous; inspect before retry)"),
    ("control-plane deployment dispatch remains disabled", "crates/sovereign/src/daemon_jobs.rs", "remote deployment saga was persisted and parked before external effects"),
    ("step receipt verifies exact command step key", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "command_step_key != new.step_key"),
    ("step receipt verifies live job lease", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "state IN ('running','inspecting') AND lease_expires_at>?"),
    ("step receipt binds application identity", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "saga_app != new.app_id.as_uuid()"),
    ("step receipt transaction stores immutable deployment identity", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "NewRemoteDeploymentStepReceipt"),
]
failed = []
for label, relative, needle in checks:
    path = ROOT / relative
    if not path.is_file() or needle not in path.read_text():
        print(f"FAIL {label}")
        failed.append(label)
    else:
        print(f"PASS {label}")
if failed:
    raise SystemExit(f"{len(failed)} P11.25 worker/runtime-policy contracts failed: {', '.join(failed)}")
print(f"PASS {len(checks)} P11.25 worker/runtime-policy source contracts")
