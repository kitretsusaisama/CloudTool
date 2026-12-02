//! `sovereign ui` -- launches the localhost web UI.

use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::Output;
use tracing::{info, instrument};

#[instrument(skip(out))]
pub async fn run(
    port: u16,
    bind: &str,
    control_plane_url: &str,
    token: Option<&str>,
    out: &Output,
) -> Dispatch {
    let addr: std::net::SocketAddr = match format!("{bind}:{port}").parse() {
        Ok(a) => a,
        Err(e) => {
            let _ = out.err(&format!("invalid bind address {bind}:{port}: {e}"));
            return Dispatch::Err(AppExit::Usage);
        }
    };
    info!(?addr, "starting sovereign ui");
    let server = sovereign_ui::UiServer::new(addr, token.map(str::to_string))
        .with_control_plane_url(control_plane_url);
    if let Err(e) = server.serve().await {
        let _ = out.err(&format!("ui server failed: {e}"));
        return Dispatch::Err(AppExit::Generic);
    }
    Dispatch::Ok
}
