//! `sovereign optimize` -- the V1.0 auto-optimizer.

use std::sync::Arc;
use std::time::Duration;

use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

#[instrument(skip(out))]
pub async fn run(app: &str, apply: bool, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            let _ = out.err(&format!("cannot open {}: {e}", db_path.display()));
            return Dispatch::Err(AppExit::Upstream);
        }
    };
    let app_row = match storage.get_app_by_name(app).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            let _ = out.err(&format!("no such app: {app}"));
            return Dispatch::Err(AppExit::Generic);
        }
        Err(e) => {
            let _ = out.err(&format!("failed to look up app: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    let windows = match storage.list_app_metrics(app_row.id, 12).await {
        Ok(w) => w,
        Err(e) => {
            let _ = out.err(&format!("failed to read metrics: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    // For V1.0 we don't have a runtime port for the agent to
    // report current resources; we synthesize a current
    // profile from the framework defaults.
    use sovereign_core::domain::framework::hints_for;
    let framework = app_row.image_ref.as_deref().unwrap_or("static");
    let family = hints_for(framework)
        .map(|h| h.family)
        .unwrap_or(sovereign_core::domain::framework::FrameworkFamily::Static);
    let defaults = sovereign_core::domain::framework::defaults_for(family);
    let current = sovereign_core::use_cases::optimize::CurrentResources {
        mem_request_mib: defaults.mem_request_mib,
        mem_limit_mib: defaults.mem_limit_mib,
        cpu_request_milli: defaults.cpu_request_milli,
        cpu_limit_milli: defaults.cpu_limit_milli,
        container_mem_mib: 0,
        cpu_cores: 0,
    };

    let result =
        sovereign_core::use_cases::optimize::tune_app_resources(framework, &windows, &current);

    if apply {
        // V0 stub: not implemented. The CLI prints the diff
        // and the operator is told to wire it via the runtime
        // port (V1.5).
        let env = Envelope::ok(serde_json::json!({
            "app": app,
            "framework": result.profile.framework,
            "actions": result.apply_actions,
            "note": "V0.1 does not auto-apply; the operator is responsible for the docker run / kubectl edit",
        }));
        let _ = out.success(&env);
    } else {
        let env = Envelope::ok(serde_json::json!({
            "app": app,
            "framework": result.profile.framework,
            "family": result.profile.family.to_string(),
            "recommendation": {
                "mem_request_mib": result.profile.mem_request_mib,
                "mem_limit_mib": result.profile.mem_limit_mib,
                "cpu_request_milli": result.profile.cpu_request_milli,
                "cpu_limit_milli": result.profile.cpu_limit_milli,
                "env": result.profile.env,
            },
            "rationale": result.profile.rationale,
            "current": result.current,
            "actions": result.apply_actions,
            "note": "dry-run; pass --apply to acknowledge (V0.1 still requires manual application)",
        }));
        let _ = out.success(&env);
    }
    // Hold the lock so the storage Arc is not dropped while
    // we still reference it.
    drop(storage);
    let _ = Duration::from_millis(0);
    Dispatch::Ok
}
