//! The six panes. Each pane owns a `Rect` and renders into it
//! on every frame.

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::state::{DashboardSnapshot, MetricsSummary};

/// Renders the "Servers" pane. Status pill is colored:
///   * healthy      -> green
///   * unreachable  -> red
///   * provisioning -> yellow
///   * everything else -> gray
pub fn render_servers(f: &mut Frame, area: Rect, snap: &DashboardSnapshot) {
    let block = Block::default().title("Servers [1]").borders(Borders::ALL);
    let items: Vec<ListItem> = snap
        .servers
        .iter()
        .map(|s| {
            let color = color_for_status(&s.status);
            let line = Line::from(vec![
                Span::styled(format!("{:>14}", s.status), Style::default().fg(color)),
                Span::raw("  "),
                Span::raw(&s.hostname),
                Span::raw("  "),
                Span::styled(
                    format!("({})", s.role),
                    Style::default().add_modifier(Modifier::ITALIC),
                ),
                Span::raw("  "),
                Span::raw(s.last_heartbeat_human.as_deref().unwrap_or("-")),
            ]);
            ListItem::new(line)
        })
        .collect();
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

pub fn render_apps(f: &mut Frame, area: Rect, snap: &DashboardSnapshot) {
    let block = Block::default().title("Apps [2]").borders(Borders::ALL);
    let items: Vec<ListItem> = snap
        .apps
        .iter()
        .map(|a| {
            let line = Line::from(vec![
                Span::styled(
                    format!("{:>14}", a.status),
                    Style::default().fg(color_for_status(&a.status)),
                ),
                Span::raw("  "),
                Span::styled(&a.name, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::raw(a.current_image.as_deref().unwrap_or("-")),
            ]);
            ListItem::new(line)
        })
        .collect();
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

pub fn render_deploys(f: &mut Frame, area: Rect, snap: &DashboardSnapshot) {
    let block = Block::default().title("Deploys [3]").borders(Borders::ALL);
    let items: Vec<ListItem> = snap
        .deploys
        .iter()
        .take(20)
        .map(|d| {
            let line = Line::from(vec![
                Span::styled(
                    format!("{:>10}", d.status),
                    Style::default().fg(color_for_status(&d.status)),
                ),
                Span::raw("  "),
                Span::raw(&d.app),
                Span::raw("  "),
                Span::raw(&d.image),
                Span::raw("  by "),
                Span::styled(
                    &d.triggered_by,
                    Style::default().add_modifier(Modifier::ITALIC),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

pub fn render_logs(f: &mut Frame, area: Rect) {
    let block = Block::default().title("Logs [4]").borders(Borders::ALL);
    let placeholder = Paragraph::new(
        "live log stream\n  (sovereign logs --app <name> --follow in a separate shell)\n",
    )
    .block(block)
    .wrap(Wrap { trim: false });
    f.render_widget(placeholder, area);
}

pub fn render_secrets(f: &mut Frame, area: Rect, snap: &DashboardSnapshot) {
    let block = Block::default().title("Secrets [5]").borders(Borders::ALL);
    let items: Vec<ListItem> = snap
        .secrets
        .iter()
        .map(|s| {
            ListItem::new(Line::from(vec![
                Span::styled(&s.app, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::raw(&s.key),
                Span::raw("  "),
                Span::styled(
                    format!("({})", s.status),
                    Style::default().fg(color_for_status(&s.status)),
                ),
            ]))
        })
        .collect();
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

pub fn render_metrics(f: &mut Frame, area: Rect, snap: &DashboardSnapshot) {
    let block = Block::default().title("Metrics [6]").borders(Borders::ALL);
    if snap.metrics.is_empty() {
        let p = Paragraph::new("  (no metrics - enable optimize: true in app.yaml)")
            .block(block)
            .wrap(Wrap { trim: false });
        f.render_widget(p, area);
        return;
    }
    let items: Vec<ListItem> = snap
        .metrics
        .iter()
        .map(|m: &MetricsSummary| {
            ListItem::new(Line::from(vec![
                Span::styled(&m.app, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::raw(format!(
                    "cpu p50/p95/p99 = {:.0}/{:.0}/{:.0}%  rss p50/p95/p99 = {}/{}/{} MiB  rps={:.0}  throttles={}",
                    m.p50_cpu, m.p95_cpu, m.p99_cpu, m.p50_rss_mib, m.p95_rss_mib, m.p99_rss_mib, m.p99_rps, m.throttles
                )),
            ]))
        })
        .collect();
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

pub fn color_for_status(s: &str) -> Color {
    match s {
        "healthy" | "Healthy" | "ok" => Color::Green,
        "unreachable" | "Unreachable" | "failed" | "Failed" => Color::Red,
        "provisioning" | "Provisioning" | "draining" | "Draining" => Color::Yellow,
        "running" | "Running" => Color::Cyan,
        _ => Color::Gray,
    }
}
