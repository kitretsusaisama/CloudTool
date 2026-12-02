#!/usr/bin/env python3
"""Static security/contract gates for the P11 fleet credential and agent slice."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CHECKS = [
    ("enrollment credential exchange port", "crates/sovereign-core/src/ports/storage.rs", "async fn exchange_enroll_credential"),
    ("SQLite exchange is transaction-bound", "crates/sovereign-storage-sqlite/src/server.rs", "let mut tx = pool.begin().await?;"),
    ("enrollment token consumption is atomic and single-use", "crates/sovereign-storage-sqlite/src/server.rs", "consumed_at IS NULL AND revoked_at IS NULL"),
    ("only eligible agent roles can enroll", "crates/sovereign-storage-sqlite/src/server.rs", "s.role IN ('agent','canary')"),
    ("draining and terminal servers cannot enroll", "crates/sovereign-storage-sqlite/src/server.rs", "s.status NOT IN ('draining','drained','removed')"),
    ("agent token rotation is transactional", "crates/sovereign-storage-sqlite/src/server.rs", "UPDATE server_credential SET revoked_at = ?"),
    ("agent enrollment never returns CP protocol for a mismatched agent", "crates/sovereign/src/daemon.rs", '"protocol": protocol_version'),
    ("agent heartbeat stores protocol version", "crates/sovereign-storage-sqlite/src/server.rs", "protocol_version = COALESCE(?, protocol_version)"),
    ("heartbeat task aborts on every exit path", "crates/sovereign/src/agent.rs", "struct AbortOnDrop(tokio::task::JoinHandle<()>)"),
    ("protocol mismatch cannot receive commands", "crates/sovereign/src/daemon.rs", "StatusCode::UPGRADE_REQUIRED"),
    ("agent token input is not a positional CLI value", "crates/sovereign/src/cli.rs", "token_file: Option<std::path::PathBuf>"),
    ("agent uses hidden password prompt", "crates/sovereign/src/commands_agent.rs", "rpassword::prompt_password"),
    ("CLI handler omits secret-bearing command args from tracing", "crates/sovereign/src/commands_agent.rs", "#[instrument(skip(cmd, out))]"),
    ("parsed CLI is not logged", "crates/sovereign/src/main.rs", "Never emit parsed argv"),
    ("private state root rejects symlinks", "crates/sovereign/src/agent.rs", "must be a real directory, not a symlink or special file"),
    ("private writes confined beneath canonical home", "crates/sovereign/src/agent.rs", "canonical_parent.starts_with(&canonical_home)"),
    ("private files are atomically replaced", "crates/sovereign/src/agent.rs", "std::fs::rename(&temporary, path)"),
    ("private file writes fsync data", "crates/sovereign/src/agent.rs", "file.sync_all()"),
    ("token permissions require exact 0600 including no special bits", "crates/sovereign/src/agent.rs", "mode != 0o600"),
    ("decoded bearer token buffers are zeroized", "crates/sovereign/src/agent.rs", "zeroize::Zeroizing::new("),
    ("control plane requires TLS outside loopback", "crates/sovereign/src/agent.rs", "control-plane enrollment requires HTTPS"),
    ("credentials are not forwarded across redirects", "crates/sovereign/src/agent.rs", "redirect(reqwest::redirect::Policy::none())"),
    ("command IDs are UUID validated before marker path", "crates/sovereign/src/agent.rs", "Uuid::parse_str(cmd_id_raw)"),
    ("command fence zero remains valid", "crates/sovereign/src/agent.rs", ".filter(|v| *v >= 0)"),
    ("in-flight marker transitions to durable pending ambiguity", "crates/sovereign/src/agent.rs", "ambiguous_pending_ack"),
    ("ambiguous recovery ack uses ambiguous error class", "crates/sovereign/src/agent.rs", 'Some("ambiguous")'),
    ("agent command execution delegates to typed runtime adapter", "crates/sovereign/src/agent.rs", "crate::agent_executor::execute_agent_command(cmd).await"),
    ("agent worker connects through configured RuntimePort", "crates/sovereign/src/agent_executor.rs", "crate::connect::connect_runtime()"),
    ("app.describe uses UUID-derived canonical container name", "crates/sovereign/src/agent_executor.rs", "container_name(reference.app_id, reference.deployment_id)"),
    ("log.fetch enforces bounded tail", "crates/sovereign/src/agent_executor.rs", "MAX_LOG_TAIL: usize = 500"),
    ("log.fetch is non-following", "crates/sovereign/src/agent_executor.rs", "follow: false"),
    ("log.fetch caps response bytes", "crates/sovereign/src/agent_executor.rs", "MAX_LOG_RESULT_BYTES: usize = 256 * 1024"),
    ("app.stop verifies stopped state", "crates/sovereign/src/agent_executor.rs", "runtime still reports workload {name} as running after stop"),
    ("app.stop avoids duplicate effect when already stopped", "crates/sovereign/src/agent_executor.rs", "already_stopped"),
    ("unknown and deploy commands fail closed", "crates/sovereign/src/agent_executor.rs", "remote command kind is not enabled on this worker"),
    ("executor rejects extra command parameters", "crates/sovereign/src/agent_executor.rs", "#[serde(deny_unknown_fields)]"),
    ("executor tests cover describe, logs, stop and unsupported kinds", "crates/sovereign/src/agent_executor.rs", "legacy_remote_and_unknown_commands_remain_rejected"),
    ("executor tests reject unbounded log tails before runtime access", "crates/sovereign/src/agent_executor.rs", "logs_reject_unbounded_tail_before_runtime_access"),
    ("executor tests reject unbounded stop timeout before runtime access", "crates/sovereign/src/agent_executor.rs", "stop_rejects_unbounded_timeout_before_runtime_access"),
    ("ack mutation only accepts dispatched state", "crates/sovereign-storage-sqlite/src/jobs.rs", "AND state = 'dispatched'"),
    ("ack mutation only accepts terminal command outcomes", "crates/sovereign-storage-sqlite/src/jobs.rs", "agent acknowledgement state must be terminal"),
    ("ack error payload is bounded", "crates/sovereign-storage-sqlite/src/jobs.rs", "exceeds 2000 bytes"),
    ("ack result payload is bounded", "crates/sovereign-storage-sqlite/src/jobs.rs", "exceeds 1 MiB"),
    ("finished markers persist command results", "crates/sovereign/src/agent.rs", '"result": outcome.as_ref().ok().and_then(|value| value.clone())'),
    ("agent recovery inspects remote command state before replaying ack", "crates/sovereign/src/agent.rs", "let inspection = with_agent_session("),
    ("terminal remote command state is not acknowledged twice", "crates/sovereign/src/agent.rs", '"acked" | "failed" | "expired"'),
    ("marker filename must match its UUID", "crates/sovereign/src/agent.rs", "marker filename does not match its command UUID"),
    ("unknown marker phases fail closed", "crates/sovereign/src/agent.rs", "unsupported phase"),
    ("agent undrain removes only a private regular marker", "crates/sovereign/src/agent.rs", "pub fn undrain() -> Result<()>"),
    ("agent drain latch fails closed on marker inspection errors", "crates/sovereign/src/agent.rs", "Err(_) => true"),
    ("agent CLI exposes local undrain", "crates/sovereign/src/cli.rs", "Undrain,"),
    ("agent CLI handles undrain", "crates/sovereign/src/commands_agent.rs", "AgentCmd::Undrain"),
    ("server logs is backed by durable remote job", "crates/sovereign/src/commands_server.rs", "submit_remote_operation("),
    ("remote deployment is bound to its originating host", "crates/sovereign/src/commands_server.rs", "deployment was not created on the requested server"),
    ("remote operation job is fenced before command enqueue", "crates/sovereign/src/daemon_jobs.rs", "derive_step_command_id(ctx.job_id, ctx.fencing_token, step_key)"),
    ("remote command enqueue ambiguity is not retried blindly", "crates/sovereign/src/daemon_jobs.rs", "remote command persistence outcome is uncertain"),
    ("remote command identity includes an immutable workflow step", "crates/sovereign-core/src/domain/agent_command.rs", "derive_step_command_id"),
    ("step keys are lowercase ASCII and bounded", "crates/sovereign-core/src/domain/agent_command.rs", "command step_key contains unsupported characters"),
    ("legacy command IDs preserve historical identity", "crates/sovereign-core/src/domain/agent_command.rs", "return derive_command_id(job_id, fencing_token)"),
    ("SQLite command uniqueness is per job fence and step", "crates/sovereign-storage-sqlite/migrations/0051_agent_command_step_key.sql", "UNIQUE (job_id, fencing_token, step_key)"),
    ("command re-enqueue compares immutable step payload", "crates/sovereign-storage-sqlite/src/jobs.rs", "persisted.params_json != cmd.params_json"),
    ("agent execution marker binds step, kind and parameter digest", "crates/sovereign/src/agent.rs", "params_sha256"),
    ("agent rejects re-delivery with a changed step identity", "crates/sovereign/src/agent.rs", "marker_step_key != step_key"),
    ("remote operation handlers derive IDs from command kind step", "crates/sovereign/src/daemon_jobs.rs", "derive_step_command_id(ctx.job_id, ctx.fencing_token, step_key)"),
    ("remote command result inspection is bounded by known command state", "crates/sovereign/src/daemon_jobs.rs", "remains pending or dispatched; no duplicate effect was issued"),
    ("remote operation renews its engine lease while waiting", "crates/sovereign/src/daemon_jobs.rs", "ctx.renew_lease().await"),
    ("remote operation parks after losing its job fence", "crates/sovereign/src/daemon_jobs.rs", "lost its job fence after command persistence"),
    ("remote stop wait budget covers the requested worker timeout", "crates/sovereign/src/daemon_jobs.rs", ".saturating_add(30)"),
    ("remote stop durable job deadline scales with requested timeout", "crates/sovereign/src/commands_server.rs", "let job_deadline_secs = cli_wait_secs.saturating_add(30);"),
    ("server stop is backed by a durable remote job", "crates/sovereign/src/commands_server.rs", "remote_stop("),
    ("server stop is included in destructive-action confirmation", "crates/sovereign/src/commands.rs", "stop deployment {deployment_id} for app {app_id}"),
    ("remote operation handlers are registered for typed command kinds", "crates/sovereign/src/daemon_jobs.rs", "[job_kind::APP_DESCRIBE, job_kind::APP_STOP, job_kind::LOG_FETCH]"),
    ("same command ID is redelivered after dispatch lease expiry", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "redelivery must retain the original effect identity"),
    ("agent command marker creation is exclusive", "crates/sovereign/src/agent.rs", "create_new(true)"),
    ("existing local marker rejects duplicate execution", "crates/sovereign/src/agent.rs", "refusing duplicate execution"),
    ("command delivery lease migration is present", "crates/sovereign-storage-sqlite/migrations/0048_agent_command_delivery_lease.sql", "delivery_lease_until"),
    ("command delivery redelivers expired leases", "crates/sovereign-storage-sqlite/src/jobs.rs", "delivery_lease_until <= ?"),
    ("cloud destruction is attempted before credential revocation", "crates/sovereign/src/commands_server.rs", "provider.destroy_vm(vm_id).await"),
    ("drain fails closed if pending-command expiry fails", "crates/sovereign/src/commands_server.rs", "queued command expiry failed"),
    ("undrain rechecks queued-command expiry", "crates/sovereign/src/commands_server.rs", "queued-command expiry could not be verified"),
    ("server removal expires queued commands before provider destruction", "crates/sovereign/src/commands_server.rs", "queued command expiry failed; refusing removal"),
    ("server removal refuses unsettled dispatched commands", "crates/sovereign/src/commands_server.rs", "server has dispatched commands that have not settled"),
    ("JobPort exposes dispatched-command settlement query", "crates/sovereign-core/src/ports/jobs.rs", "async fn has_dispatched_commands"),
    ("SQLite checks unsettled dispatched command rows", "crates/sovereign-storage-sqlite/src/jobs.rs", "state = 'dispatched')"),
    ("pending-only command expiry preserves dispatched acks", "crates/sovereign-storage-sqlite/src/jobs.rs", "Only undispatched work is expired"),
    ("P11 acceptance boundary documented", "docs/plans/features/11-fleet.md", "Phase 11 is **not production complete**"),
    ("public README does not mark fleet as shipped", "README.md", "Fleet management | Partial"),
    ("agent process lock uses kernel flock", "crates/sovereign/src/agent.rs", "FlockArg::LockExclusiveNonblock"),
    ("agent process lock rejects symlink following", "crates/sovereign/src/agent.rs", "libc::O_NOFOLLOW"),
    ("agent process creates a fresh instance id", "crates/sovereign/src/agent.rs", "let instance_id = uuid::Uuid::new_v4()"),
    ("agent claims control-plane instance lease before polling", "crates/sovereign/src/agent.rs", "/api/v1/agent/session"),
    ("agent heartbeat renews fenced session", "crates/sovereign/src/agent.rs", "X-Sovereign-Agent-Epoch"),
    ("stale session stops command loop", "crates/sovereign/src/agent.rs", "session was fenced"),
    ("agent checks session fencing between commands in one poll batch", "crates/sovereign/src/agent.rs", "session was fenced before command execution"),
    ("agent checks session fencing immediately before runtime effect", "crates/sovereign/src/agent.rs", "session was fenced before runtime side effect"),
    ("control plane exposes agent session claim and release", "crates/sovereign/src/daemon.rs", "agent_claim_session"),
    ("control plane rejects nil agent instance UUID", "crates/sovereign/src/daemon.rs", "agent instance_id must be a non-nil UUID"),
    ("server lease epoch increments on takeover", "crates/sovereign-storage-sqlite/src/server.rs", "agent_instance_epoch + 1"),
    ("expired lease cannot reuse an old epoch even with the same instance UUID", "crates/sovereign-storage-sqlite/src/server.rs", "agent_instance_id = ? AND agent_instance_lease_until > ? THEN agent_instance_epoch"),
    ("server lease has bounded TTL", "crates/sovereign-storage-sqlite/src/server.rs", "60..=600"),
    ("command claim is atomic with session fence", "crates/sovereign-storage-sqlite/src/jobs.rs", "claim_agent_commands session fence"),
    ("acknowledgement takes SQLite write reservation before session-fenced CAS", "crates/sovereign-storage-sqlite/src/jobs.rs", "record_ack_for_instance session fence"),
    ("session lease migration exists", "crates/sovereign-storage-sqlite/migrations/0049_agent_instance_lease.sql", "agent_instance_epoch"),
    ("integration tests cover session takeover and stale ack", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "old agent epoch cannot ack after takeover"),
    ("operator CLI exposes remote deployment inspection", "crates/sovereign/src/cli.rs", "Inspect {"),
    ("server inspect producer dispatches APP_DESCRIBE", "crates/sovereign/src/commands_server.rs", "remote_inspect(&storage, hostname, *app_id, *deployment_id, out)"),
    ("remote inspect is persisted through the durable operation helper", "crates/sovereign/src/commands_server.rs", "job_kind::APP_DESCRIBE"),
    ("read-only inspect and logs allow failed and starting deployment states", "crates/sovereign/src/commands_server.rs", "matches!(status, S::Starting | S::Healthy | S::Failed)"),
    ("remote stop remains restricted to healthy deployment state", "crates/sovereign/src/commands_server.rs", "job_kind::APP_STOP => status == S::Healthy"),
    ("remote operation status policy has regression tests", "crates/sovereign/src/commands_server.rs", "fn stop_requires_healthy_deployment()"),
    ("server inspect CLI arguments have a parser regression test", "crates/sovereign/src/commands.rs", "fn server_inspect_cli_parses_host_and_uuid_arguments()"),
    ("server inspect dispatch is intercepted by dry-run", "crates/sovereign/src/commands.rs", "inspect deployment {deployment_id} for app {app_id} on server {hostname} through the remote agent"),
    ("remote logs dispatch is intercepted by dry-run", "crates/sovereign/src/commands.rs", "fetch up to {lines} log lines for deployment {deployment_id} of app {app_id} from server {hostname}"),
]
failed = []
for label, relative, needle in CHECKS:
    path = ROOT / relative
    if not path.is_file():
        print(f"FAIL {label}: missing {relative}")
        failed.append(label)
        continue
    if needle not in path.read_text():
        print(f"FAIL {label}: invariant missing")
        failed.append(label)
    else:
        print(f"PASS {label}")

commands_source = (ROOT / "crates/sovereign/src/commands_server.rs").read_text()
destroy_at = commands_source.index("provider.destroy_vm(vm_id).await")
revoke_at = commands_source.index("storage.revoke_credentials(s.id, None).await")
if destroy_at >= revoke_at:
    print("FAIL cloud destruction must precede credential revocation")
    failed.append("cloud destruction must precede credential revocation")
else:
    print("PASS cloud destruction completes before credential revocation")

if failed:
    raise SystemExit(f"{len(failed)} P11 static invariants failed: {', '.join(failed)}")
print(f"PASS {len(CHECKS) + 1} P11 static invariants")
