//! The axum server. Listens on 127.0.0.1:7879 by default;
//! opens the default browser to / when started.
//!
//! Every data page fetches `GET {control-plane}/api/v1/dashboard`
//! (bearer token when configured) and renders real rows. When the
//! daemon is unreachable the pages degrade to an error banner — still
//! HTTP 200 so the HTMX 5s poll keeps retrying.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use tokio::net::TcpListener;
use tracing::{info, instrument};

use crate::pages;
use sovereign_proto::DashboardResponse;

/// Timeout for one control-plane snapshot fetch. Short: the browser
/// polls every 5s, and a hung fetch must not pile up.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared state for the page handlers.
#[derive(Clone)]
struct UiState {
    control_plane_url: Arc<str>,
    token: Arc<Option<String>>,
    client: reqwest::Client,
}

impl UiState {
    /// Fetch `GET {control_plane}/api/v1/dashboard`.
    async fn fetch_snapshot(&self) -> Result<DashboardResponse, String> {
        let endpoint = format!(
            "{}/api/v1/dashboard",
            self.control_plane_url.trim_end_matches('/')
        );
        let mut req = self.client.get(&endpoint);
        if let Some(t) = self.token.as_ref() {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.map_err(|e| {
            format!(
                "cannot reach control plane at {}: {e}",
                self.control_plane_url
            )
        })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!(
                "control plane rejected the request ({status}) - is SOVEREIGN_TOKEN set?"
            ));
        }
        resp.json::<DashboardResponse>()
            .await
            .map_err(|e| format!("invalid response from control plane: {e}"))
    }
}

/// The UI server. Construct with `UiServer::new(addr, token)`
/// and call `serve().await` to block on the listener.
#[derive(Clone)]
pub struct UiServer {
    addr: SocketAddr,
    /// The CLI bearer token, forwarded to the control plane.
    token: Arc<Option<String>>,
    /// Where the daemon lives. The UI is a separate process, so this
    /// is the same `--url` the CLI uses.
    control_plane_url: Arc<str>,
}

impl UiServer {
    pub fn new(addr: SocketAddr, token: Option<String>) -> Self {
        Self {
            addr,
            token: Arc::new(token),
            control_plane_url: Arc::from("http://127.0.0.1:7878"),
        }
    }

    /// Default constructor: 127.0.0.1:7879, no token (the UI is
    /// intended to be local-only).
    pub fn default_local() -> Self {
        Self::new(
            "127.0.0.1:7879".parse().expect("hardcoded addr is valid"),
            None,
        )
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.addr = SocketAddr::from(([127, 0, 0, 1], port));
        self
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Arc::new(Some(token.into()));
        self
    }

    /// Point the UI at a control plane (default `http://127.0.0.1:7878`).
    pub fn with_control_plane_url(mut self, url: impl Into<String>) -> Self {
        self.control_plane_url = Arc::from(url.into().trim_end_matches('/').to_string());
        self
    }

    /// Build the axum router. Public for tests.
    pub fn router(&self) -> Router {
        let state = UiState {
            control_plane_url: self.control_plane_url.clone(),
            token: self.token.clone(),
            client: reqwest::Client::builder()
                .timeout(FETCH_TIMEOUT)
                .build()
                .expect("reqwest client builder fails only on bad TLS config"),
        };
        Router::new()
            .route("/", get(index))
            .route("/apps", get(apps_page))
            .route("/servers", get(servers_page))
            .route("/deploys", get(deploys_page))
            .route("/logs", get(logs_page))
            .route("/secrets", get(secrets_page))
            .route("/settings", get(settings_page))
            .route("/ui/partials/dashboard", get(dashboard_partial))
            .with_state(state)
    }

    /// Bind and serve until the process is killed.
    #[instrument(skip(self))]
    pub async fn serve(self) -> anyhow::Result<()> {
        let listener = TcpListener::bind(self.addr).await?;
        info!("sovereign ui listening on http://{}", self.addr);
        let router = self.router();
        axum::serve(listener, router.into_make_service()).await?;
        Ok(())
    }
}

async fn index() -> Html<String> {
    Html(pages::render_index())
}

/// Shared: fetch the snapshot, render the page with it, or fall back
/// to the unreachable banner. Always 200 so HTMX keeps polling.
async fn snapshot_page(
    state: &UiState,
    render: impl FnOnce(&DashboardResponse) -> String,
) -> Html<String> {
    match state.fetch_snapshot().await {
        Ok(snap) => Html(render(&snap)),
        Err(e) => Html(pages::render_unreachable(&e)),
    }
}

async fn dashboard_partial(State(state): State<UiState>) -> Html<String> {
    snapshot_page(&state, pages::render_dashboard_partial).await
}

async fn apps_page(State(state): State<UiState>) -> Html<String> {
    snapshot_page(&state, pages::render_apps_page).await
}

async fn servers_page(State(state): State<UiState>) -> Html<String> {
    snapshot_page(&state, pages::render_servers_page).await
}

async fn deploys_page(State(state): State<UiState>) -> Html<String> {
    snapshot_page(&state, pages::render_deploys_page).await
}

async fn secrets_page(State(state): State<UiState>) -> Html<String> {
    snapshot_page(&state, pages::render_secrets_page).await
}

async fn logs_page() -> Html<String> {
    Html(pages::render_logs_page())
}

async fn settings_page() -> Html<String> {
    Html(pages::render_settings_page())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn make_server() -> UiServer {
        UiServer::default_local()
    }

    #[tokio::test]
    async fn index_returns_html() {
        let app = make_server().router();
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(resp.status().is_success());
        // axum defaults to text/plain for `String`; that's fine.
        // The body must be the HTML.
        let body = axum::body::to_bytes(resp.into_body(), 32 * 1024)
            .await
            .unwrap();
        let s = String::from_utf8_lossy(&body);
        assert!(s.starts_with("<!doctype html>"));
    }

    #[tokio::test]
    async fn all_pages_return_200() {
        let app = make_server().router();
        for path in [
            "/",
            "/apps",
            "/servers",
            "/deploys",
            "/logs",
            "/secrets",
            "/settings",
            "/ui/partials/dashboard",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(resp.status().is_success(), "{path} -> {}", resp.status());
        }
    }

    /// With no daemon on the default control-plane URL, data pages
    /// must render the unreachable banner (still 200) — never a 500.
    #[tokio::test]
    async fn data_pages_degrade_to_unreachable_banner() {
        // Point at a port nothing listens on (port 1 = privileged,
        // never bound in tests).
        let server = make_server().with_control_plane_url("http://127.0.0.1:1");
        let app = server.router();
        let resp = app
            .oneshot(Request::builder().uri("/apps").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("Control plane unreachable"), "got:\n{s}");
    }

    #[tokio::test]
    async fn with_port_changes_addr() {
        let s = UiServer::default_local().with_port(9090);
        assert_eq!(s.addr.port(), 9090);
    }

    #[test]
    fn control_plane_url_trailing_slash_trimmed() {
        let s = UiServer::default_local().with_control_plane_url("http://x:1/");
        assert_eq!(&*s.control_plane_url, "http://x:1");
    }
}
