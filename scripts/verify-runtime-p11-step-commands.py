#!/usr/bin/env python3
"""Static P11.25 checks for durable, step-scoped agent command identities."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks = [
    ("domain step-key validator", "crates/sovereign-core/src/domain/agent_command.rs", "validate_command_step_key"),
    ("step-scoped deterministic UUID", "crates/sovereign-core/src/domain/agent_command.rs", "format!(\"{job_id}:{fencing_token}:step:{step_key}\")"),
    ("legacy command identity compatibility", "crates/sovereign-core/src/domain/agent_command.rs", "return derive_command_id(job_id, fencing_token)"),
    ("durable step-key migration", "crates/sovereign-storage-sqlite/migrations/0051_agent_command_step_key.sql", "UNIQUE (job_id, fencing_token, step_key)"),
    ("migration labels existing rows legacy", "crates/sovereign-storage-sqlite/migrations/0051_agent_command_step_key.sql", "'legacy', kind"),
    ("storage validates derived ID", "crates/sovereign-storage-sqlite/src/jobs.rs", "agent command id does not match its job fence and step_key"),
    ("storage refuses immutable payload rebinding", "crates/sovereign-storage-sqlite/src/jobs.rs", "persisted.params_json != cmd.params_json"),
    ("worker handler uses stable step key", "crates/sovereign/src/daemon_jobs.rs", "derive_step_command_id(ctx.job_id, ctx.fencing_token, step_key)"),
    ("command kind and workflow step key are independent", "crates/sovereign/src/daemon_jobs.rs", "pub fn new_with_step_key("),
    ("worker rejects invalid configured step keys", "crates/sovereign/src/daemon_jobs.rs", "invalid remote command step key"),
    ("agent marker records parameter digest", "crates/sovereign/src/agent.rs", '"params_sha256": params_sha256'),
    ("redelivery validates marker step identity", "crates/sovereign/src/agent.rs", "marker_step_key != step_key"),
    ("finished marker preserves command identity metadata", "crates/sovereign/src/agent.rs", "let finished_marker = serde_json::json!({"),
    ("recovery verifies command identity before acknowledgement", "crates/sovereign/src/agent.rs", "validate_recovered_command_identity(&remote, &item)?"),
    ("storage integration test covers independent steps", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "one_job_fence_can_own_multiple_immutable_step_commands"),
]
failed = []
for label, rel, needle in checks:
    path = ROOT / rel
    if not path.is_file() or needle not in path.read_text():
        print(f"FAIL {label}")
        failed.append(label)
    else:
        print(f"PASS {label}")
if failed:
    raise SystemExit(f"{len(failed)} P11.25 checks failed: {', '.join(failed)}")
print(f"PASS {len(checks)} P11.25 step-command source contracts")
