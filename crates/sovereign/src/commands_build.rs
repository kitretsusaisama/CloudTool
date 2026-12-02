use clap::Subcommand;
use sovereign_core::domain::{AppId, BuildId};
use crate::commands::Dispatch;
use crate::commands_daemon::build_store;
use crate::exit::AppExit;
use crate::output::Output;

#[derive(Subcommand, Debug, Clone)]
pub enum BuildCommands {
    /// List on-host build records for an application.
    List {
        /// Target application ID or name.
        #[arg(long)]
        app: String,
        /// Maximum records to display.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Inspect or tail logs of a build.
    Logs {
        /// Build record ID.
        id: String,
        /// Follow output live.
        #[arg(short, long)]
        follow: bool,
    },
}

pub async fn run(cmd: &BuildCommands, out: &Output) -> Dispatch {
    let store = match build_store().await {
        Some(s) => s,
        None => {
            let _ = out.err("Failed to connect to storage");
            return Dispatch::Err(AppExit::Generic);
        }
    };

    match cmd {
        BuildCommands::List { app, limit } => {
            let app_id = match store.get_app_by_name(app).await {
                Ok(Some(a)) => a.id,
                Ok(None) => match uuid::Uuid::parse_str(app) {
                    Ok(u) => AppId::from(u),
                    Err(_) => {
                        let _ = out.err(&format!("Application not found: {app}"));
                        return Dispatch::Err(AppExit::Usage);
                    }
                },
                Err(e) => {
                    let _ = out.err(&format!("Storage error: {e}"));
                    return Dispatch::Err(AppExit::Generic);
                }
            };

            let records = match store.list_build_records(app_id, *limit).await {
                Ok(r) => r,
                Err(e) => {
                    let _ = out.err(&format!("Failed to list build records: {e}"));
                    return Dispatch::Err(AppExit::Generic);
                }
            };

            if records.is_empty() {
                let _ = out.text(&format!("No build records found for app {app}."));
                return Dispatch::Ok;
            }

            let _ = out.text(&format!("{:<36} {:<10} {:<10} {:<12} {:<20}", "BUILD ID", "STATE", "ENGINE", "DIGEST", "STARTED AT"));
            let _ = out.text(&"-".repeat(95));
            for r in records {
                let digest_str = r.image_digest.as_ref().map(|d| &d.as_str()[..12.min(d.as_str().len())]).unwrap_or("-");
                let _ = out.text(&format!(
                    "{:<36} {:<10} {:<10} {:<12} {:<20}",
                    r.id,
                    r.state.as_str(),
                    r.engine_kind.as_str(),
                    digest_str,
                    r.started_at.as_secs()
                ));
            }
        }
        BuildCommands::Logs { id, follow: _ } => {
            let build_id = match id.parse::<BuildId>() {
                Ok(b) => b,
                Err(e) => {
                    let _ = out.err(&format!("Invalid build ID: {e}"));
                    return Dispatch::Err(AppExit::Usage);
                }
            };

            let record = match store.get_build_record(build_id).await {
                Ok(Some(r)) => r,
                Ok(None) => {
                    let _ = out.err(&format!("Build record {id} not found"));
                    return Dispatch::Err(AppExit::Usage);
                }
                Err(e) => {
                    let _ = out.err(&format!("Storage error: {e}"));
                    return Dispatch::Err(AppExit::Generic);
                }
            };

            let _ = out.text(&format!("=== Build {} ({}) ===", record.id, record.state.as_str()));
            if let Some(err) = record.error {
                let _ = out.err(&format!("Error: {err}"));
            }
            if let Some(log) = record.log_ref {
                let _ = out.text("--- Logs ---");
                let _ = out.text(&log);
            } else {
                let _ = out.text("No captured logs available for this build.");
            }
        }
    }

    Dispatch::Ok
}
