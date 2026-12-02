//! `sovereign tui` -- launches the ratatui dashboard.

use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::Output;
use tracing::{info, instrument};

#[instrument(skip(out))]
pub async fn run(
    control_plane_url: &str,
    refresh_ms: u64,
    token: Option<&str>,
    out: &Output,
) -> Dispatch {
    info!(refresh_ms, "starting sovereign tui");
    let _ = out; // out is unused; the TUI owns the terminal
    let mut dash = sovereign_tui::Dashboard::new(control_plane_url).with_refresh_ms(refresh_ms);
    if let Some(t) = token {
        dash = dash.with_token(t);
    }
    if let Err(e) = dash.run().await {
        eprintln!("tui error: {e:#}");
        return Dispatch::Err(AppExit::Generic);
    }
    Dispatch::Ok
}
