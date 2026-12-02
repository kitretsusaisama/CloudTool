//! `sovereign agent` -- the agent role.

use crate::agent;
use crate::cli::AgentCmd;
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};
use tracing::instrument;

#[instrument(skip(cmd, out))]
pub async fn run(cmd: &AgentCmd, out: &Output) -> Dispatch {
    match cmd {
        AgentCmd::Enroll { url, token_file } => {
            let mut token = if let Some(path) = token_file {
                if let Err(e) = agent::check_secure_token_permissions(path) {
                    let _ = out.err(&format!("unsafe enrollment token file: {e:#}"));
                    return Dispatch::Err(AppExit::Usage);
                }
                match std::fs::read_to_string(path) {
                    Ok(value) => value,
                    Err(e) => {
                        let _ = out.err(&format!("cannot read enrollment token file {}: {e}", path.display()));
                        return Dispatch::Err(AppExit::Usage);
                    }
                }
            } else {
                match rpassword::prompt_password("One-time enrollment token: ") {
                    Ok(value) => value,
                    Err(e) => {
                        let _ = out.err(&format!("cannot read enrollment token securely: {e}"));
                        return Dispatch::Err(AppExit::Usage);
                    }
                }
            };
            let enroll_result = agent::enroll(url, &token).await;
            zeroize::Zeroize::zeroize(&mut token);
            match enroll_result {
                Ok(r) => {
                    let env = Envelope::ok(serde_json::json!({
                        "agent_home": r.agent_home.display().to_string(),
                        "token_path": r.token_path.display().to_string(),
                        "config_path": r.config_path.display().to_string(),
                        "server_id": r.server_id,
                    }));
                    let _ = out.success(&env);
                    Dispatch::Ok
                }
                Err(e) => {
                    let _ = out.err(&format!("enroll failed: {e:#}"));
                    Dispatch::Err(AppExit::Generic)
                }
            }
        },
        AgentCmd::Start => match agent::start().await {
            Ok(()) => Dispatch::Ok,
            Err(e) => {
                let _ = out.err(&format!("start failed: {e:#}"));
                Dispatch::Err(AppExit::Generic)
            }
        },
        AgentCmd::Status => match agent::status().await {
            Ok(st) => {
                let env = Envelope::ok(st);
                let _ = out.success(&env);
                Dispatch::Ok
            }
            Err(e) => {
                let _ = out.err(&format!("status failed: {e:#}"));
                Dispatch::Err(AppExit::Generic)
            }
        },
        AgentCmd::Drain => match agent::drain() {
            Ok(()) => {
                let env = Envelope::ok(serde_json::json!({ "draining": true }));
                let _ = out.success(&env);
                Dispatch::Ok
            }
            Err(e) => {
                let _ = out.err(&format!("drain failed: {e:#}"));
                Dispatch::Err(AppExit::Generic)
            }
        },
        AgentCmd::Undrain => match agent::undrain() {
            Ok(()) => {
                let env = Envelope::ok(serde_json::json!({ "draining": false }));
                let _ = out.success(&env);
                Dispatch::Ok
            }
            Err(e) => {
                let _ = out.err(&format!("undrain failed: {e:#}"));
                Dispatch::Err(AppExit::Generic)
            }
        },
    }
}
