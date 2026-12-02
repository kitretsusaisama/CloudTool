// `sovereign mcp` — serve Model Context Protocol server.

use std::sync::Arc;

use sovereign_core::ports::StoragePort;
use sovereign_core::rbac::Actor;
use sovereign_core::state::{AppState, WakeHandles};
use sovereign_mcp::stdio::run_stdio;
use sovereign_mcp::{ToolContext, Transport};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::{Cmd, McpCmd};
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::Output;

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let mcp_cmd = match cmd {
        Cmd::Mcp { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

    match mcp_cmd {
        McpCmd::Serve {
            stdio,
            allow_mutations,
            actor: actor_opt,
        } => {
            if !*stdio {
                let _ = out.err("error: --stdio is required in V1 (HTTP is served by the daemon)");
                return Dispatch::Err(AppExit::Usage);
            }

            let db_path = connect::default_db_path();
            let sqlite = match SqliteState::open(&db_path).await {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    let _ = out.err(&format!(
                        "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                        db_path.display()
                    ));
                    return Dispatch::Err(AppExit::Upstream);
                }
            };
            let storage = sqlite.clone() as Arc<dyn StoragePort>;
            let jobs_port = Some(sqlite as Arc<dyn sovereign_core::ports::JobPort>);

            let runtime = match connect::connect_runtime().await {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = out.err(&format!("runtime error: {e}"));
                    return Dispatch::Err(AppExit::Upstream);
                }
            };

            let secrets = connect::connect_secrets().await;
            let proxy = connect::connect_proxy(&storage).await;
            let native = Some(Arc::new(crate::native_runtime::NativeRuntime::new())
                as Arc<dyn sovereign_core::ports::SystemdNativePort>);

            let state = AppState {
                storage,
                runtime,
                proxy,
                secrets,
                backup: None,
                native,
                wake: WakeHandles::default(),
                db_path,
            };

            let actor_str = actor_opt.as_deref().unwrap_or("operator");
            let actor = Actor::from_str_loose(actor_str);
            if matches!(actor, Actor::Anonymous) {
                let _ = out.err(&format!("invalid actor `{actor_str}`"));
                return Dispatch::Err(AppExit::Usage);
            }

            let ctx = ToolContext {
                state,
                jobs: jobs_port,
                actor,
                mutations_allowed: *allow_mutations,
                transport: Transport::Stdio,
                call_id: None,
                engine_status: None,
                route_state: None,
            };

            if let Err(e) = run_stdio(ctx).await {
                let _ = out.err(&format!("mcp stdio server error: {e}"));
                return Dispatch::Err(AppExit::Generic);
            }

            Dispatch::Ok
        }
    }
}

