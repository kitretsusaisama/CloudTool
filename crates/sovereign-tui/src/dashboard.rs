//! The dashboard loop. Owns the ratatui terminal, polls the
//! control plane, and renders the six panes.

use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::Terminal;
use tokio::time::interval;

use crate::panes;
use crate::state::DashboardSnapshot;

/// How long a single poll may take before it is abandoned. Bounded so
/// a hung daemon cannot stall the UI loop indefinitely.
const POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// The dashboard. Construct with `Dashboard::new(control_plane_url)`
/// and call `run().await` to start the loop.
pub struct Dashboard {
    url: String,
    token: Option<String>,
    refresh_ms: u64,
}

impl Dashboard {
    pub fn new(url: impl Into<String>) -> Self {
        let url = url.into();
        warn_if_cleartext_token(&url);
        Self {
            url,
            token: None,
            refresh_ms: 500,
        }
    }

    /// Attach the API bearer token used for `GET /api/v1/dashboard`.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn with_refresh_ms(mut self, ms: u64) -> Self {
        self.refresh_ms = ms;
        self
    }

    /// Run the dashboard. Returns when the user presses `q` or
    /// `Ctrl+C`. Poll failures keep the last good snapshot and surface
    /// the error in the title bar — a flapping network must not blank
    /// the dashboard.
    pub async fn run(self) -> Result<()> {
        let backend = CrosstermBackend::new(std::io::stderr());
        let mut terminal = Terminal::new(backend)?;
        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(
            std::io::stderr(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture
        )?;

        let res = self.event_loop(&mut terminal).await;

        // Restore terminal on the way out.
        crossterm::terminal::disable_raw_mode()?;
        crossterm::execute!(
            std::io::stderr(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::event::DisableMouseCapture
        )?;
        res
    }

    async fn event_loop(
        &self,
        terminal: &mut Terminal<CrosstermBackend<std::io::Stderr>>,
    ) -> Result<()> {
        let client = reqwest::Client::builder().timeout(POLL_TIMEOUT).build()?;
        let mut ticker = interval(Duration::from_millis(self.refresh_ms));
        let mut snap = DashboardSnapshot::default();
        let mut last_error: Option<String> = None;
        let mut active_pane: u8 = 0; // 0=Servers, 1=Apps, 2=Deploys, 3=Logs, 4=Secrets, 5=Metrics

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    match poll_snapshot(&client, &self.url, self.token.as_deref()).await {
                        Ok(s) => {
                            snap = s;
                            last_error = None;
                        }
                        Err(e) => {
                            // Keep the last good snapshot; only the
                            // error banner changes.
                            last_error = Some(format!("{e:#}"));
                        }
                    }
                    render(terminal, &snap, active_pane, &self.url, last_error.as_deref())?;
                }
                evt = read_event() => {
                    match evt? {
                        Event::Key(k) if k.kind == KeyEventKind::Press => match k.code {
                            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                            KeyCode::Char('c') if k.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => return Ok(()),
                            KeyCode::Tab => active_pane = (active_pane + 1) % 6,
                            KeyCode::BackTab => active_pane = (active_pane + 5) % 6,
                            KeyCode::Char('1') => active_pane = 0,
                            KeyCode::Char('2') => active_pane = 1,
                            KeyCode::Char('3') => active_pane = 2,
                            KeyCode::Char('4') => active_pane = 3,
                            KeyCode::Char('5') => active_pane = 4,
                            KeyCode::Char('6') => active_pane = 5,
                            _ => {}
                        },
                        _ => {}
                    }
                    render(terminal, &snap, active_pane, &self.url, last_error.as_deref())?;
                }
            }
        }
    }
}

fn render(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stderr>>,
    snap: &DashboardSnapshot,
    active: u8,
    url: &str,
    error: Option<&str>,
) -> Result<()> {
    terminal.draw(|f| {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(f.area());

        let title = format!(
            " sovereign tui  |  control plane: {}  |  pane: {}{}",
            url,
            pane_name(active),
            match error {
                Some(e) => format!("  |  POLL ERROR: {e}"),
                None => String::new(),
            }
        );
        let mut style = ratatui::style::Style::default()
            .add_modifier(ratatui::style::Modifier::BOLD | ratatui::style::Modifier::REVERSED);
        if error.is_some() {
            style = style.fg(ratatui::style::Color::Red);
        }
        let bar = ratatui::widgets::Paragraph::new(title).style(style);
        f.render_widget(bar, chunks[0]);

        let body = chunks[1];
        match active {
            0 => panes::render_servers(f, body, snap),
            1 => panes::render_apps(f, body, snap),
            2 => panes::render_deploys(f, body, snap),
            3 => panes::render_logs(f, body),
            4 => panes::render_secrets(f, body, snap),
            _ => panes::render_metrics(f, body, snap),
        }

        let footer = " [Tab] pane   1-6 jump   q quit";
        let bar = ratatui::widgets::Paragraph::new(footer).style(
            ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
        );
        f.render_widget(bar, chunks[2]);
    })?;
    Ok(())
}

fn pane_name(idx: u8) -> &'static str {
    match idx {
        0 => "Servers",
        1 => "Apps",
        2 => "Deploys",
        3 => "Logs",
        4 => "Secrets",
        _ => "Metrics",
    }
}

async fn read_event() -> Result<Event> {
    // crossterm's blocking event read wrapped in spawn_blocking.
    Ok(tokio::task::spawn_blocking(event::read).await??)
}

/// Fetch `GET {url}/api/v1/dashboard` and parse the snapshot.
///
/// Sends the bearer token when one was configured; a 4xx/5xx is an
/// error (the caller keeps the previous snapshot and shows the banner).
async fn poll_snapshot(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<DashboardSnapshot> {
    let endpoint = format!("{}/api/v1/dashboard", url.trim_end_matches('/'));
    let mut req = client.get(&endpoint);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await?.error_for_status()?;
    let snap: DashboardSnapshot = resp.json().await?;
    Ok(snap)
}

/// The TUI authenticates with a bearer token; over plain http to a
/// non-loopback host that token travels in cleartext. Warn so the
/// operator switches to https or stunnel instead of discovering it.
fn warn_if_cleartext_token(url: &str) {
    let lowercase = url.to_ascii_lowercase();
    if !lowercase.starts_with("http://") {
        return;
    }
    let host_is_local = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|h| lowercase.contains(h));
    if !host_is_local {
        tracing::warn!(
            url = %url,
            "control plane URL is plain http on a non-loopback host; \
             API tokens will be sent in cleartext — use https"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_name_covers_all() {
        for i in 0..6 {
            assert!(!pane_name(i).is_empty());
        }
    }

    #[test]
    fn cleartext_warning_targets_non_loopback_http() {
        // Loopback http is the documented local-first default: no warn
        // path triggered (function must not panic).
        warn_if_cleartext_token("http://127.0.0.1:7878");
        warn_if_cleartext_token("https://ops.example.com");
    }

    /// The real poll: a spawned control plane serves a valid snapshot;
    /// `poll_snapshot` must fetch and parse it.
    #[tokio::test]
    async fn poll_snapshot_fetches_and_parses() {
        use axum::response::IntoResponse;

        let app = axum::Router::new().route(
            "/api/v1/dashboard",
            axum::routing::get(|| async {
                let snap = DashboardSnapshot {
                    last_updated_unix: 42,
                    ..Default::default()
                };
                axum::Json(snap).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::builder()
            .timeout(POLL_TIMEOUT)
            .build()
            .unwrap();
        let snap = poll_snapshot(&client, &format!("http://{addr}"), None)
            .await
            .expect("poll");
        assert_eq!(snap.last_updated_unix, 42);
    }

    /// A 401 from the control plane must surface as an error (the
    /// caller keeps the last good snapshot and shows the banner).
    #[tokio::test]
    async fn poll_snapshot_surfaces_auth_error() {
        let app = axum::Router::new().route(
            "/api/v1/dashboard",
            axum::routing::get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::builder()
            .timeout(POLL_TIMEOUT)
            .build()
            .unwrap();
        let err = poll_snapshot(&client, &format!("http://{addr}"), None)
            .await
            .expect_err("401 must be an error");
        assert!(format!("{err:#}").contains("401"), "got: {err:#}");
    }

    /// The bearer token must actually be attached (regression guard for
    /// the header plumbing).
    #[tokio::test]
    async fn poll_snapshot_sends_bearer_token() {
        use axum::response::IntoResponse;
        use sovereign_proto::DashboardResponse;

        let app = axum::Router::new().route(
            "/api/v1/dashboard",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                if auth == "Bearer test-token-123" {
                    axum::Json(DashboardResponse::default()).into_response()
                } else {
                    axum::http::StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::builder()
            .timeout(POLL_TIMEOUT)
            .build()
            .unwrap();
        // Trailing slash must be tolerated.
        let snap = poll_snapshot(&client, &format!("http://{addr}/"), Some("test-token-123"))
            .await
            .expect("authenticated poll");
        assert_eq!(snap.last_updated_unix, 0);
    }
}
