//! Sovereign web UI (V1.0, F7 of the V1 spec).
//!
//! `sovereign ui` starts an axum server on
//! `127.0.0.1:7879` (or `SOVEREIGN_UI_PORT`) and opens the
//! default browser to it. The UI is a small set of HTMX-powered
//! pages: dashboard, apps, servers, deploys, logs, secrets,
//! settings. There is no JavaScript framework and no build
//! step; the HTML is rendered as Rust strings.
//!
//! Auth: the same bearer token used by the CLI (the
//! `X-Sovereign-Token` header). Read-only by default; mutating
//! actions require the token. The UI is single-user, local-first.
//! Public exposure requires explicit `--bind 0.0.0.0`.

#![deny(unsafe_code)]

pub mod pages;
pub mod server;

pub use pages::render_index;
pub use server::UiServer;
