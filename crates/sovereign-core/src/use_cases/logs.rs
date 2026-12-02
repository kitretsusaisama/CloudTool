// Open logs use case: RBAC check, dispatch to Docker runtime or systemd native journal,
// and dynamic secret redaction.

use futures::StreamExt;
use crate::domain::{AppId, DeployMode};
use crate::error::AppError;
use crate::ports::{container_name, LogOptions, LogStream};
use crate::rbac::{self, Action, Actor};
use crate::redact::Redactor;
use crate::state::AppState;
use tracing::warn;

/// Open a log stream for the app's current deployment.
pub async fn open_logs(
    state: &AppState,
    app_id: AppId,
    actor: &str,
    opts: LogOptions,
) -> Result<LogStream, AppError> {
    let parsed_actor = Actor::from_str_loose(actor);
    rbac::check(&parsed_actor, Action::AppLogs).map_err(|e| AppError::Unauthorized(e.to_string()))?;

    if opts.since.is_some_and(|timestamp| timestamp < 0) {
        return Err(AppError::validation("log since must be a non-negative Unix timestamp"));
    }
    if opts.grep.as_ref().is_some_and(|pattern| pattern.len() > 256 || pattern.chars().any(char::is_control)) {
        return Err(AppError::validation("log grep must be at most 256 bytes and contain no control characters"));
    }
    let opts = LogOptions {
        tail: opts.tail.clamp(1, 10_000),
        ..opts
    };

    let app = state
        .storage
        .get_app(app_id)
        .await?
        .ok_or_else(|| AppError::not_found("app"))?;

    let deployment = state
        .storage
        .get_current_deployment(app_id)
        .await?
        .ok_or_else(|| AppError::validation("no deployment to read logs from"))?;

    if deployment.target_server.is_some() {
        if opts.follow {
            return Err(AppError::coded(
                "remote_follow_unsupported",
                501,
                "remote log follow is not supported; remote logs.tail is not yet enabled because the worker result must be redacted before ledger persistence",
            ));
        }
        return Err(AppError::coded(
            "remote_logs_use_server_command",
            501,
            "remote log tail is unavailable: the legacy worker stores raw results before redaction, so no remote log command was dispatched",
        ));
    }

    // Resolve the redaction set before opening the stream. A missing vault is
    // an explicitly degraded mode (warn and continue, as documented); a
    // partially decryptable vault is not: continuing would leak whichever
    // secret happened to fail decryption.
    let secret_rows = state.storage.list_secrets(app_id).await.map_err(|error| {
        AppError::internal(format!("cannot load app secrets for log redaction: {error}"))
    })?;
    let redactor = match &state.secrets {
        Some(secrets_port) => {
            let mut pairs = Vec::with_capacity(secret_rows.len());
            for row in secret_rows {
                let decrypted = secrets_port.decrypt(&row.ciphertext).map_err(|error| {
                    warn!(key = %row.key, error = %error, "failed to decrypt an app secret; refusing unredacted log stream");
                    AppError::internal("one or more app secrets could not be decrypted for log redaction")
                })?;
                let value = String::from_utf8(decrypted).map_err(|_| {
                    AppError::internal("an app secret is not valid UTF-8 and cannot be safely redacted")
                })?;
                if value.contains('\n') || value.contains('\r') {
                    return Err(AppError::internal(
                        "an app secret contains line breaks; line-framed log output cannot guarantee complete redaction",
                    ));
                }
                pairs.push((row.key, value));
            }
            Redactor::try_from_secrets(pairs.into_iter()).map_err(|reason| {
                AppError::internal(format!("cannot safely redact app secrets: {reason}"))
            })?
        }
        None if secret_rows.is_empty() => {
            warn!(app_id = %app_id, "vault unavailable but this app has no stored secrets; logs contain no vault-derived values to redact");
            Redactor::default()
        }
        None => {
            warn!(app_id = %app_id, secret_count = secret_rows.len(), "vault unavailable while app secrets exist; refusing to return potentially unredacted logs");
            return Err(AppError::internal(
                "app secrets exist but the vault is unavailable; log streaming is refused because safe redaction cannot be guaranteed",
            ));
        }
    };

    let raw_stream: LogStream = match app.deploy_mode {
        DeployMode::Native => {
            if let Some(native) = &state.native {
                native.journal(&app.name, &opts).await?
            } else {
                return Err(AppError::internal(
                    "no native runtime port configured for native app logs",
                ));
            }
        }
        DeployMode::Pull | DeployMode::Build | DeployMode::Pack => {
            let cname = container_name(app.id, deployment.id);
            state.runtime.logs(&cname, &opts).await?
        }
    };

    let grep_pat = opts.grep.clone();
    let mapped = raw_stream.filter_map(move |item_res| {
        let redactor = redactor.clone();
        let grep_pat = grep_pat.clone();
        async move {
            match item_res {
                Ok(mut line) => {
                    line.line = redactor.apply(&line.line);
                    if let Some(pattern) = &grep_pat {
                        if !line.line.contains(pattern) {
                            return None;
                        }
                    }
                    Some(Ok(line))
                }
                Err(e) => Some(Err(e)),
            }
        }
    });

    Ok(Box::pin(mapped))
}

