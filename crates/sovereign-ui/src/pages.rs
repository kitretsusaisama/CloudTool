//! The HTML pages. We render to strings rather than use a
//! template engine; the pages are small enough that the
//! string-rendering cost is negligible.
//!
//! SECURITY: every server-provided string (hostnames, app names, image
//! refs, error messages) is passed through [`escape_html`] — app names
//! originate from git remotes, so they are attacker-influenced.

use sovereign_proto::{DashboardResponse, DeploySummary, SecretSummary};

/// Escape a string for interpolation into HTML text or attributes.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// CSS pill class for a status string (mirrors the TUI's palette).
fn pill_class(status: &str) -> &'static str {
    match status {
        "healthy" | "active" | "succeeded" => "pill green",
        "unreachable" | "failed" | "retired" => "pill red",
        "provisioning" | "in_progress" | "pending" | "rotating" | "stopped" => "pill yellow",
        _ => "pill gray",
    }
}

/// Render `then` relative to `now` as "3m ago".
fn humanize_age(now: i64, then: i64) -> String {
    let dt = now.saturating_sub(then);
    if dt < 0 {
        return "in the future".to_string();
    }
    if dt < 60 {
        return format!("{dt}s ago");
    }
    if dt < 3600 {
        return format!("{}m ago", dt / 60);
    }
    if dt < 86_400 {
        return format!("{}h ago", dt / 3600);
    }
    format!("{}d ago", dt / 86_400)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The full HTML document: head + nav + the given `<main>` content.
fn shell(main: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>sovereign</title>
  <script src="https://unpkg.com/htmx.org@1.9.10"></script>
  <style>
    body {{ font: 14px -apple-system, system-ui, sans-serif; margin: 0; background: #0c0c10; color: #eee; }}
    header {{ padding: 12px 24px; background: #16161c; border-bottom: 1px solid #2a2a35; display: flex; align-items: center; gap: 24px; }}
    header h1 {{ font-size: 16px; margin: 0; }}
    header a {{ color: #9aa0a6; text-decoration: none; }}
    header a:hover {{ color: #fff; }}
    main {{ padding: 24px; max-width: 1200px; margin: 0 auto; }}
    .row {{ display: flex; gap: 24px; flex-wrap: wrap; }}
    .card {{ background: #16161c; border: 1px solid #2a2a35; border-radius: 8px; padding: 16px; min-width: 280px; }}
    .card h2 {{ font-size: 14px; margin: 0 0 12px; color: #9aa0a6; text-transform: uppercase; letter-spacing: 0.5px; }}
    table {{ width: 100%; border-collapse: collapse; }}
    th, td {{ text-align: left; padding: 6px 8px; border-bottom: 1px solid #2a2a35; }}
    th {{ color: #9aa0a6; font-weight: 500; }}
    .pill {{ display: inline-block; padding: 2px 8px; border-radius: 4px; font-size: 11px; }}
    .pill.green {{ background: #143a25; color: #6ce5a3; }}
    .pill.red {{ background: #3a1414; color: #e56c6c; }}
    .pill.yellow {{ background: #3a2e14; color: #e5c46c; }}
    .pill.gray {{ background: #2a2a35; color: #9aa0a6; }}
  </style>
</head>
<body>
  <header>
    <h1>sovereign</h1>
    <a href="/">Dashboard</a>
    <a href="/apps">Apps</a>
    <a href="/servers">Servers</a>
    <a href="/deploys">Deploys</a>
    <a href="/logs">Logs</a>
    <a href="/secrets">Secrets</a>
    <a href="/settings">Settings</a>
  </header>
  <main>{main}</main>
</body>
</html>"#
    )
}

/// The dashboard. HTMX polls `/ui/partials/dashboard` every 5s for the
/// live region.
pub fn render_index() -> String {
    shell(
        r#"<div hx-get="/ui/partials/dashboard" hx-trigger="load, every 5s" hx-swap="innerHTML">
    <p style="color:#9aa0a6">loading dashboard...</p>
  </div>"#,
    )
}

/// The dashboard partial. Re-fetched by HTMX every 5s; a fragment.
pub fn render_dashboard_partial(snap: &DashboardResponse) -> String {
    let now = unix_now();
    let mut html = String::from(r#"<div class="row">"#);

    // Servers card.
    html.push_str(r#"<div class="card"><h2>Servers</h2>"#);
    if snap.servers.is_empty() {
        html.push_str(
            "<p>No servers registered yet &mdash; run <code>sovereign agent enroll</code> on a host.</p>",
        );
    } else {
        html.push_str("<table><tr><th>Status</th><th>Host</th><th>Role</th><th>Seen</th></tr>");
        for s in &snap.servers {
            html.push_str(&format!(
                "<tr><td><span class=\"{}\">{}</span></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                pill_class(&s.status),
                escape_html(&s.status),
                escape_html(&s.hostname),
                escape_html(&s.role),
                escape_html(s.last_heartbeat_human.as_deref().unwrap_or("-")),
            ));
        }
        html.push_str("</table>");
    }
    html.push_str("</div>");

    // Recent deploys card.
    html.push_str(r#"<div class="card"><h2>Recent deploys</h2>"#);
    if snap.deploys.is_empty() {
        html.push_str("<p>No deploys yet &mdash; push to a git remote with a webhook, or run <code>sovereign deploy</code>.</p>");
    } else {
        html.push_str(
            "<table><tr><th>Status</th><th>App</th><th>Image</th><th>When</th><th>By</th></tr>",
        );
        for d in snap.deploys.iter().take(8) {
            html.push_str(&deploy_row(d, now));
        }
        html.push_str("</table>");
    }
    html.push_str("</div></div>");
    html
}

/// One deploy table row (shared by the dashboard card and the
/// deploys page).
fn deploy_row(d: &DeploySummary, now: i64) -> String {
    format!(
        "<tr><td><span class=\"{}\">{}</span></td><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
        pill_class(&d.status),
        escape_html(&d.status),
        escape_html(&d.app),
        escape_html(&d.image),
        escape_html(&humanize_age(now, d.started_at)),
        escape_html(&d.triggered_by),
    )
}

/// One secret table row. KEY ONLY — values never reach the UI.
fn secret_row(s: &SecretSummary) -> String {
    format!(
        "<tr><td><span class=\"{}\">{}</span></td><td>{}</td><td><code>{}</code></td></tr>",
        pill_class(&s.status),
        escape_html(&s.status),
        escape_html(&s.app),
        escape_html(&s.key),
    )
}

pub fn render_apps_page(snap: &DashboardResponse) -> String {
    let now = unix_now();
    let mut body = String::from("<h2>Apps</h2>");
    if snap.apps.is_empty() {
        body.push_str("<p>No apps registered &mdash; run <code>sovereign app create</code>.</p>");
    } else {
        body.push_str(
            "<table><tr><th>Status</th><th>Name</th><th>Owner</th><th>Image</th><th>Deployed</th></tr>",
        );
        for a in &snap.apps {
            body.push_str(&format!(
                "<tr><td><span class=\"{}\">{}</span></td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
                pill_class(&a.status),
                escape_html(&a.status),
                escape_html(&a.name),
                escape_html(&a.owner),
                escape_html(a.current_image.as_deref().unwrap_or("-")),
                escape_html(
                    &a.deployed_at
                        .map(|t| humanize_age(now, t))
                        .unwrap_or_else(|| "-".to_string())
                ),
            ));
        }
        body.push_str("</table>");
    }
    shell(&body)
}

pub fn render_servers_page(snap: &DashboardResponse) -> String {
    let mut body = String::from("<h2>Servers</h2>");
    if snap.servers.is_empty() {
        body.push_str(
            "<p>No servers registered &mdash; run <code>sovereign agent enroll</code>.</p>",
        );
    } else {
        body.push_str(
            "<table><tr><th>Status</th><th>Hostname</th><th>Role</th><th>Last heartbeat</th></tr>",
        );
        for s in &snap.servers {
            body.push_str(&format!(
                "<tr><td><span class=\"{}\">{}</span></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                pill_class(&s.status),
                escape_html(&s.status),
                escape_html(&s.hostname),
                escape_html(&s.role),
                escape_html(s.last_heartbeat_human.as_deref().unwrap_or("-")),
            ));
        }
        body.push_str("</table>");
    }
    shell(&body)
}

pub fn render_deploys_page(snap: &DashboardResponse) -> String {
    let now = unix_now();
    let mut body = String::from("<h2>Deploys</h2>");
    if snap.deploys.is_empty() {
        body.push_str(
            "<p>No deploys yet &mdash; use <code>sovereign deploy</code> or a git webhook.</p>",
        );
    } else {
        body.push_str(
            "<table><tr><th>Status</th><th>App</th><th>Image</th><th>When</th><th>By</th></tr>",
        );
        for d in &snap.deploys {
            body.push_str(&deploy_row(d, now));
        }
        body.push_str("</table>");
    }
    shell(&body)
}

pub fn render_secrets_page(snap: &DashboardResponse) -> String {
    let mut body = String::from("<h2>Secrets</h2>");
    if snap.secrets.is_empty() {
        body.push_str(
            "<p>No secrets stored &mdash; values are encrypted at rest; add one with <code>sovereign secret set</code>.</p>",
        );
    } else {
        body.push_str("<table><tr><th>Status</th><th>App</th><th>Key</th></tr>");
        for s in &snap.secrets {
            body.push_str(&secret_row(s));
        }
        body.push_str("</table>");
    }
    shell(&body)
}

pub fn render_logs_page() -> String {
    shell(
        r#"<h2>Logs</h2>
<p>For live log streaming, use <code>sovereign logs --app &lt;name&gt; --follow</code> in a terminal.</p>"#,
    )
}

pub fn render_settings_page() -> String {
    shell(
        r#"<h2>Settings</h2>
<p>CLI: <code>sovereign config show</code> &mdash; shows data dir, control plane URL, etc.</p>"#,
    )
}

/// Banner shown when the control plane cannot be reached. The error
/// text is escaped: it embeds URLs and transport errors.
pub fn render_unreachable(err: &str) -> String {
    shell(&format!(
        r#"<div class="card"><h2>Control plane unreachable</h2>
<p>{}</p>
<p>Is <code>sovereign daemon start</code> running? The UI retries every 5 seconds.</p></div>"#,
        escape_html(err)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_proto::{AppSummary, ServerSummary};

    #[test]
    fn index_has_doctype() {
        let s = render_index();
        assert!(s.starts_with("<!doctype html>"));
        assert!(s.contains("htmx"));
    }

    #[test]
    fn dashboard_partial_has_cards() {
        let s = render_dashboard_partial(&DashboardResponse::default());
        assert!(s.contains("Servers"));
        assert!(s.contains("Recent deploys"));
    }

    #[test]
    fn pages_render() {
        let snap = DashboardResponse::default();
        for s in [
            render_apps_page(&snap),
            render_servers_page(&snap),
            render_deploys_page(&snap),
            render_logs_page(),
            render_secrets_page(&snap),
            render_settings_page(),
        ] {
            assert!(!s.is_empty());
        }
    }

    #[test]
    fn escape_html_neutralizes_markup() {
        assert_eq!(
            escape_html(r#"<script>alert("x") & 'y'</script>"#),
            "&lt;script&gt;alert(&quot;x&quot;) &amp; &#39;y&#39;&lt;/script&gt;"
        );
    }

    /// Hostnames come from enrolling hosts (untrusted); a hostile
    /// hostname must not inject markup.
    #[test]
    fn dashboard_escapes_untrusted_fields() {
        let snap = DashboardResponse {
            servers: vec![ServerSummary {
                hostname: r#"<img src=x onerror=alert(1)>"#.into(),
                status: "healthy".into(),
                role: "worker".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let html = render_servers_page(&snap);
        assert!(!html.contains("<img"), "injection survived: {html}");
        assert!(html.contains("&lt;img"), "expected escaped text: {html}");
    }

    #[test]
    fn unreachable_banner_escapes_error() {
        let html = render_unreachable(r#"<script>alert(1)</script>"#);
        assert!(!html.contains("<script>alert(1)"), "injection survived");
        assert!(html.contains("&lt;script&gt;"));
    }

    /// Real rows render from a populated snapshot.
    #[test]
    fn pages_render_real_rows() {
        let snap = DashboardResponse {
            apps: vec![AppSummary {
                name: "api".into(),
                owner: "user:alice".into(),
                status: "active".into(),
                current_image: Some("ghcr.io/me/api:v3".into()),
                ..Default::default()
            }],
            secrets: vec![SecretSummary {
                app: "api".into(),
                key: "DATABASE_URL".into(),
                status: "active".into(),
            }],
            ..Default::default()
        };
        let apps = render_apps_page(&snap);
        assert!(apps.contains("ghcr.io/me/api:v3"));
        assert!(apps.contains("user:alice"));
        let secrets = render_secrets_page(&snap);
        assert!(secrets.contains("DATABASE_URL"));
        assert!(secrets.contains("api"));
    }
}
