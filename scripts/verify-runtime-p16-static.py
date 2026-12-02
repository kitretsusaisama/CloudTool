#!/usr/bin/env python3
"""P16 app-log/exec source-contract verifier.

This checks the static implementation contracts only. It does not compile
Rust, exercise a live Docker/systemd runtime, or qualify network behavior.
"""
from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CHECKS: list[str] = []


def read(path: str) -> str:
    target = ROOT / path
    if not target.is_file():
        raise AssertionError(f"missing required file: {path}")
    return target.read_text(encoding="utf-8")


def require(name: str, condition: bool) -> None:
    if not condition:
        raise AssertionError(name)
    CHECKS.append(name)


runtime_port = read("crates/sovereign-core/src/ports/runtime.rs")
logs_usecase = read("crates/sovereign-core/src/use_cases/logs.rs")
exec_usecase = read("crates/sovereign-core/src/use_cases/exec.rs")
redactor = read("crates/sovereign-core/src/redact.rs")
rbac = read("crates/sovereign-core/src/rbac.rs")
cli = read("crates/sovereign/src/cli.rs")
commands_logs = read("crates/sovereign/src/commands_logs.rs")
commands_exec = read("crates/sovereign/src/commands_exec.rs")
native_runtime = read("crates/sovereign/src/native_runtime.rs")
docker_runtime = read("crates/sovereign-runtime-docker/src/lib.rs")
daemon = read("crates/sovereign/src/daemon.rs")
agent_executor = read("crates/sovereign/src/agent_executor.rs")
daemon_jobs = read("crates/sovereign/src/daemon_jobs.rs")
server_commands = read("crates/sovereign/src/commands_server.rs")
plan = read("docs/plans/features/16-app-logs-exec.md")
readme = read("README.md")
openapi = json.loads(read("crates/sovereign/openapi.json"))

# Runtime contract and native/Docker adapters.
require("runtime port exposes structured bounded logs", "async fn logs" in runtime_port and "pub struct LogOptions" in runtime_port and "pub struct LogLine" in runtime_port)
require("runtime port exposes non-interactive exec contract", "pub struct ExecOptions" in runtime_port and "pub struct ExecResult" in runtime_port and "async fn exec" in runtime_port)
require("native journal uses argv-only journalctl JSON", 'Command::new("journalctl")' in native_runtime and '.arg("-o")' in native_runtime and '.arg("json")' in native_runtime and "MAX_JOURNAL_LINE_BYTES" in native_runtime)
require("native journal child is killed when consumer drops stream", "cmd.kill_on_drop(true)" in native_runtime and "try_unfold((child, reader)" in native_runtime)
require("native journal parses timestamp, message bytes, and priority", "__REALTIME_TIMESTAMP" in native_runtime and '"MESSAGE"' in native_runtime and '"PRIORITY"' in native_runtime)

# Redaction contract.
require("redaction includes short non-empty values", "if !value.is_empty()" in redactor and "Short values are redacted too" in redactor)
require("redaction bounds secret count and value size", "MAX_REDACTION_SECRETS: usize = 512" in redactor and "MAX_REDACTION_SECRET_BYTES: usize = 16 * 1024" in redactor)
require("redaction labels are sanitized and needles longest-first", "safe_label(&key)" in redactor and "needles.sort_by(|a, b| b.0.len().cmp(&a.0.len()))" in redactor and "matches!(*character" in redactor)
require("redaction tests exact matching and hard bounds", "redactor_is_exact_case_sensitive_and_sanitizes_labels" in redactor and "oversized_secret_sets_fail_closed" in redactor)
require("redaction markers are single-pass and cannot be reprocessed", "This is a single pass over the original input" in redactor and "markers are never scanned again" in redactor and "generated_markers_are_not_reprocessed_as_secret_values" in redactor)
require("logs decrypt all secrets or refuse incomplete redaction", "secrets_port.decrypt" in logs_usecase and "cannot safely redact app secrets" in logs_usecase and "refusing to return potentially unredacted logs" in logs_usecase)
require("logs redact before applying grep", "line.line = redactor.apply(&line.line)" in logs_usecase and logs_usecase.index("line.line = redactor.apply(&line.line)") < logs_usecase.index("line.line.contains(pattern)"))
require("exec decrypts secrets and redacts output before presentation cap", "secrets_port.decrypt" in exec_usecase and "redactor.apply(&result.stdout)" in exec_usecase and "redactor.apply(&result.stderr)" in exec_usecase)
require("exec suppresses potentially split secret fragments", "if result.stdout_truncated" in exec_usecase and "if result.stderr_truncated" in exec_usecase)

# Local logs CLI and HTTP bounds.
require("CLI exposes log filter formats and timestamps", all(flag in cli for flag in ("since: Option<String>", "grep: Option<String>", "json: bool", "no_timestamps: bool")))
require("CLI does not require Docker for native or remote targets", "app.deploy_mode != DeployMode::Native" in commands_logs and "target_server.is_none()" in commands_logs and "no_runtime()" in commands_logs)
require("HTTP JSON logs enforce lines bytes and line caps", "APP_LOGS_MAX_LINES: usize = 2_000" in daemon and "APP_LOGS_MAX_WIRE_BYTES: usize = 1024 * 1024" in daemon and "APP_LOGS_MAX_LINE_BYTES: usize = 16 * 1024" in daemon)
require("HTTP SSE bounds lifetime and uses keepalive and buffering headers", "APP_LOGS_STREAM_MAX_AGE" in daemon and "Duration::from_secs(15)" in daemon and '"x-accel-buffering"' in daemon and '"no-store"' in daemon)
require("HTTP log routes require app.logs", "require_app_logs" in daemon and "Action::AppLogs" in daemon)

# Guarded exec and Docker runtime isolation.
require("exec is default-off in CLI and API startup gate", 'SOVEREIGN_ALLOW_EXEC' in commands_exec and "APP_EXEC_ENABLED_AT_STARTUP" in daemon and "StatusCode::NOT_FOUND" in daemon)
require("exec body is capped and timeout below daemon deadline", "DefaultBodyLimit::max(64 * 1024)" in daemon and "APP_EXEC_HTTP_MAX_TIMEOUT_SECS: u64 = 90" in daemon)
require("exec bounds argument count size timeout and output", "EXEC_MAX_ARG_COUNT: usize = 256" in exec_usecase and "32 * 1024" in exec_usecase and "EXEC_MAX_TIMEOUT" in exec_usecase and "EXEC_MAX_OUTPUT" in exec_usecase)
require("exec rejects NUL and audits deployment identity", "argv arguments must not contain NUL bytes" in exec_usecase and '"deployment_id": deployment.id.to_string()' in exec_usecase)
require("exec records append-only request and completion audit without output", '"action": "requested"' in exec_usecase and '"action": "completed"' in exec_usecase and '"stdout"' not in exec_usecase[exec_usecase.index('"action": "completed"'):exec_usecase.index('"action": "completed"') + 500])
require("exec RBAC role set separates AppExec from AppLogs", "Action::AppExec" in rbac and "AppExec," in rbac)
require("Docker starts fixed-path supervisor under env-i without a shell", 'const EXEC_ENV_BINARY: &str = "/usr/bin/env"' in docker_runtime and 'const EXEC_TIMEOUT_BINARY: &str = "/usr/bin/timeout"' in docker_runtime and '"-i".to_string()' in docker_runtime and '"sh".to_string()' not in docker_runtime)
require("Docker reassembles split log frames and bounds lines", "append_docker_log_frame" in docker_runtime and "MAX_LOG_LINE_BYTES: usize = 64 * 1024" in docker_runtime and "docker_log_lines_are_reassembled_before_redaction" in docker_runtime)
require("Docker captures raw bounded bytes and propagates stream errors", "append_bounded_bytes" in docker_runtime and "Ok(Err(error)) => return Err(error)" in docker_runtime and "attach_deadline" in docker_runtime and "exit_code == 124" in docker_runtime)
require("CLI refuses native exec before Docker connection", "DeployMode::Native" in commands_exec and commands_exec.index("DeployMode::Native") < commands_exec.index("connect_runtime()"))
require("exec CLI nonzero child exit propagates", "if res.exit_code != 0" in commands_exec)

# Remote path is deliberately disabled until the secret boundary is moved worker-side.
require("legacy worker log.fetch does not read runtime logs", "legacy log.fetch is disabled" in agent_executor and "runtime.logs(" not in agent_executor[agent_executor.index("job_kind::LOG_FETCH"):agent_executor.index("job_kind::APP_STOP")])
require("legacy remote log job is not registered", "for kind in [job_kind::APP_DESCRIBE, job_kind::APP_STOP]" in daemon_jobs)
require("remote server logs CLI refuses unsafe legacy ledger path", "remote logs are temporarily disabled" in server_commands)
require("remote logs and exec refuse rather than misroute local runtime", "remote log tail is unavailable" in logs_usecase and "remote_exec_unsupported" in exec_usecase)

# API description and operator docs stay in sync.
paths = openapi["paths"]
require("OpenAPI includes bounded log and opt-in exec routes", "/api/v1/apps/{app}/logs" in paths and "/api/v1/apps/{app}/logs/stream" in paths and "/api/v1/apps/{app}/exec" in paths)
require("OpenAPI exposes actual logs bounds and exec API deadline", "truncated" in openapi["components"]["schemas"]["AppLogsResponse"]["properties"] and openapi["components"]["schemas"]["ExecRequest"]["properties"]["timeout_secs"]["maximum"] == 90)
require("plan records incomplete remote phase and missing toolchain qualification", "16.4 — Remote logs/exec: intentionally not enabled" in plan and "`cargo`, `rustc` and `rustfmt` are not" in plan)
require("README describes exec opt-in and remote log unavailability", "SOVEREIGN_ALLOW_EXEC=1 sovereign exec" in readme and "Remote log retrieval is intentionally disabled" in readme)

print(f"P16 static contract: {len(CHECKS)}/{len(CHECKS)} passed")
for name in CHECKS:
    print(f"  PASS  {name}")
