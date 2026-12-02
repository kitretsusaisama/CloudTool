// Non-interactive, bounded, guarded app exec use case.
// The requested argv runs only after the Docker adapter's env -i wrapper
// clears the inherited container environment. Output is redacted before the
// caller or audit surface can observe it.

use std::time::Duration;

use crate::domain::audit::kind;
use crate::domain::{AppId, AuditEvent, DeployMode, DeploymentStatus, Timestamp};
use crate::error::AppError;
use crate::ports::{container_name, ExecOptions, ExecResult};
use crate::rbac::{self, Action, Actor};
use crate::redact::Redactor;
use crate::state::AppState;
use tracing::warn;

const EXEC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const EXEC_MAX_TIMEOUT: Duration = Duration::from_secs(300);
const EXEC_DEFAULT_OUTPUT: usize = 64 * 1024;
const EXEC_MAX_OUTPUT: usize = 256 * 1024;
const EXEC_MAX_ARG_COUNT: usize = 256;

/// Execute a command non-interactively in an app's healthy container.
///
/// Exec remains opt-in (`SOVEREIGN_ALLOW_EXEC=1`). The request is durably
/// audited before the external effect; completion/failure is separately
/// appended because audit rows are immutable. Neither event stores output.
pub async fn exec_in_app(
    state: &AppState,
    app_id: AppId,
    actor: &str,
    argv: Vec<String>,
    opts: ExecOptions,
) -> Result<ExecResult, AppError> {
    if std::env::var("SOVEREIGN_ALLOW_EXEC").as_deref() != Ok("1") {
        return Err(AppError::coded(
            "exec_disabled",
            403,
            "exec is disabled: SOVEREIGN_ALLOW_EXEC=1 is required",
        ));
    }

    if argv.is_empty() || argv.first().is_some_and(String::is_empty) {
        return Err(AppError::validation("argv and argv[0] must not be empty"));
    }
    if argv.len() > EXEC_MAX_ARG_COUNT {
        return Err(AppError::validation("argv contains more than 256 arguments"));
    }
    let mut total_len = 0usize;
    for arg in &argv {
        if arg.contains('\0') {
            return Err(AppError::validation("argv arguments must not contain NUL bytes"));
        }
        if arg.is_empty() {
            // Empty arguments are valid POSIX argv entries. Retain them, but
            // count their zero-byte length and never reinterpret them as shell.
            continue;
        }
        if arg.len() > 4096 {
            return Err(AppError::validation("argv argument exceeds 4 KiB maximum length"));
        }
        total_len = total_len.checked_add(arg.len()).ok_or_else(|| {
            AppError::validation("total argv length overflow")
        })?;
    }
    if total_len > 32 * 1024 {
        return Err(AppError::validation("total argv exceeds 32 KiB limit"));
    }

    let parsed_actor = Actor::from_str_loose(actor);
    rbac::check(&parsed_actor, Action::AppExec)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let app = state
        .storage
        .get_app(app_id)
        .await?
        .ok_or_else(|| AppError::not_found("app"))?;

    if app.deploy_mode == DeployMode::Native {
        return Err(AppError::coded(
            "exec_unsupported",
            501,
            "exec is only supported on Docker-backed applications",
        ));
    }

    let deployment = state
        .storage
        .get_current_deployment(app_id)
        .await?
        .ok_or_else(|| AppError::validation("no deployment found for app"))?;
    if deployment.status != DeploymentStatus::Healthy {
        return Err(AppError::validation(format!(
            "current deployment {} is not healthy (status: {})",
            deployment.id, deployment.status
        )));
    }
    if deployment.target_server.is_some() {
        return Err(AppError::coded(
            "remote_exec_unsupported",
            501,
            "remote exec is not enabled for this deployment; no remote command was dispatched",
        ));
    }

    // Do not let a fake/third-party RuntimePort bypass the contract bounds.
    let output_limit = if opts.max_output == 0 {
        EXEC_DEFAULT_OUTPUT
    } else {
        opts.max_output.min(EXEC_MAX_OUTPUT)
    };
    // Ask the adapter for the full hard-bounded envelope, then redact before
    // applying the caller's smaller presentation limit. Truncating raw output
    // first could cut a credential in half and leak its prefix/suffix.
    let runtime_opts = ExecOptions {
        timeout: if opts.timeout.is_zero() {
            EXEC_DEFAULT_TIMEOUT
        } else {
            opts.timeout.min(EXEC_MAX_TIMEOUT)
        },
        max_output: EXEC_MAX_OUTPUT,
    };

    // Exec is more sensitive than logs: if any stored secret cannot be
    // decrypted, refuse to execute rather than risk returning its plaintext.
    let secret_rows = state.storage.list_secrets(app_id).await.map_err(|error| {
        AppError::internal(format!("cannot load app secrets for exec redaction: {error}"))
    })?;
    let redactor = match &state.secrets {
        Some(secrets_port) => {
            let mut pairs = Vec::with_capacity(secret_rows.len());
            for row in secret_rows {
                let decrypted = secrets_port.decrypt(&row.ciphertext).map_err(|error| {
                    warn!(key = %row.key, error = %error, "failed to decrypt an app secret; refusing exec without complete output redaction");
                    AppError::internal("one or more app secrets could not be decrypted for exec output redaction")
                })?;
                let value = String::from_utf8(decrypted).map_err(|_| {
                    AppError::internal("an app secret is not valid UTF-8 and cannot be safely redacted")
                })?;
                pairs.push((row.key, value));
            }
            Redactor::try_from_secrets(pairs.into_iter()).map_err(|reason| {
                AppError::internal(format!("cannot safely redact app secrets: {reason}"))
            })?
        }
        None if secret_rows.is_empty() => Redactor::default(),
        None => {
            return Err(AppError::internal(
                "app secrets exist but the vault is unavailable; exec is refused because output cannot be safely redacted",
            ));
        }
    };

    let safe_argv: Vec<String> = argv.iter().map(|arg| redactor.apply(arg)).collect();
    let actor_name = parsed_actor.to_actor_string();
    let target = Some(format!("app:{}", app.id));

    state.storage.append_audit(AuditEvent {
        id: None,
        ts: Timestamp::now(),
        actor: actor_name.clone(),
        kind: kind::APP_EXEC,
        target: target.clone(),
        payload: serde_json::json!({
            "action": "requested",
            "app_id": app.id.to_string(),
            "deployment_id": deployment.id.to_string(),
            "argv": safe_argv.clone(),
            "timeout_secs": runtime_opts.timeout.as_secs(),
            "max_output_bytes_per_stream": output_limit,
        }),
        policy_decision: Some(serde_json::json!({"allow": true, "action": "app.exec"})),
    }).await?;

    let cname = container_name(app.id, deployment.id);
    let mut result = match state.runtime.exec(&cname, &argv, &runtime_opts).await {
        Ok(result) => result,
        Err(error) => {
            state.storage.append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: actor_name,
                kind: kind::APP_EXEC,
                target,
                payload: serde_json::json!({
                    "action": "failed",
                    "app_id": app.id.to_string(),
                    "deployment_id": deployment.id.to_string(),
                    "argv": safe_argv.clone(),
                    "error_code": error.code(),
                }),
                policy_decision: Some(serde_json::json!({"allow": true, "action": "app.exec"})),
            }).await?;
            return Err(error);
        }
    };

    // Apply the secret redactor before the operator's output cap. If the
    // adapter already truncated a stream at its hard envelope, suppress that
    // stream entirely: the cut may have split a credential, so a partial
    // fragment cannot be proven safe to disclose.
    let (stdout, stdout_truncated) = if result.stdout_truncated {
        ("[output suppressed: runtime output limit reached]".to_string(), true)
    } else {
        truncate_utf8(&redactor.apply(&result.stdout), output_limit)
    };
    let (stderr, stderr_truncated) = if result.stderr_truncated {
        ("[output suppressed: runtime output limit reached]".to_string(), true)
    } else {
        truncate_utf8(&redactor.apply(&result.stderr), output_limit)
    };
    result.stdout = stdout;
    result.stderr = stderr;
    result.stdout_truncated |= stdout_truncated;
    result.stderr_truncated |= stderr_truncated;

    state.storage.append_audit(AuditEvent {
        id: None,
        ts: Timestamp::now(),
        actor: actor_name,
        kind: kind::APP_EXEC,
        target,
        payload: serde_json::json!({
            "action": "completed",
            "app_id": app.id.to_string(),
            "deployment_id": deployment.id.to_string(),
            "argv": safe_argv.clone(),
            "exit_code": result.exit_code,
            "duration_ms": result.duration_ms,
            "stdout_bytes": result.stdout.len(),
            "stderr_bytes": result.stderr.len(),
            "stdout_truncated": result.stdout_truncated,
            "stderr_truncated": result.stderr_truncated,
        }),
        policy_decision: Some(serde_json::json!({"allow": true, "action": "app.exec"})),
    }).await?;

    Ok(result)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

#[cfg(test)]
mod tests {
    use super::truncate_utf8;

    #[test]
    fn output_limit_never_splits_a_utf8_codepoint() {
        let (value, truncated) = truncate_utf8("a€b", 2);
        assert_eq!(value, "a");
        assert!(truncated);
    }

    #[test]
    fn output_under_limit_is_unchanged() {
        let (value, truncated) = truncate_utf8("hello", 5);
        assert_eq!(value, "hello");
        assert!(!truncated);
    }
}
