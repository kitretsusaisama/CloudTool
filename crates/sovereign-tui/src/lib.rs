//! Sovereign TUI dashboard (V1.0, F6 of the V1 spec).
//!
//! `sovereign tui` launches a fullscreen ratatui dashboard
//! that polls the control plane over its `/api/v1/...` REST
//! endpoints. The dashboard has six panes:
//!
//! 1. Servers  - every Server row, status pill, role, last heartbeat
//! 2. Apps     - every App row, deploy status, current image
//! 3. Deploys  - the last N Deployment rows
//! 4. Logs     - tail of the most-recently-deployed app
//! 5. Secrets  - the secret keys (not values!) for the selected app
//! 6. Metrics  - last-hour p50/p95/p99 CPU + RSS for the selected app
//!
//! Pane switch: `Tab` (next) or `1`..`6` (jump). Quit: `q` or `Ctrl+C`.
//! The dashboard is a pure-Rust binary (no node, no browser); the
//! `crossterm` backend is the same one the existing CLI uses.

#![deny(unsafe_code)]

pub mod dashboard;
pub mod panes;
pub mod state;

pub use dashboard::Dashboard;
pub use state::{AppSummary, DeploySummary, MetricsSummary, SecretSummary, ServerSummary};
