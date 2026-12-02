// Sovereign Application Runtime — F1 + F2 binary entry point.
// See docs/phase-00-mvp.md §F1 and §F2, and docs/tech-stack.md §3.

mod admission;
mod agent;
mod agent_executor;
mod app_yaml;
// T1 authorization matrix (role x route tier + tenant boundary). The
// plan's `tests/authz_matrix.rs` cannot link a binary-only crate, so
// the suite lives in-crate.
#[cfg(test)]
mod authz_matrix;
mod chatops_host;
mod cheatsheet;
mod cli;
mod commands;
mod commands_agent;
mod commands_app;
mod commands_backup;
mod commands_build;
mod commands_bench;
mod commands_db;
mod commands_audit;
mod commands_chatops;
mod commands_daemon;
mod commands_deploy;
mod commands_deployment;
mod commands_dev;
mod commands_doctor;
mod commands_domain;
mod commands_dr;
mod commands_exec;
mod commands_explain;
mod commands_hosting;
mod commands_ha;
mod commands_init;
mod commands_job;
mod commands_le;
mod commands_login;
mod commands_logs;
mod commands_mcp;
mod commands_notify;
mod commands_optimize;
mod commands_preview;
mod commands_policy;
mod policy_evidence;
mod policy_inventory;
mod commands_rollback;
mod commands_secret;
mod commands_server;
mod commands_service;
mod commands_source;
mod commands_status;
mod commands_token;
mod commands_tui;
mod commands_ui;
mod commands_update;
mod commands_user;
mod commands_validate;
mod config;
mod connect;
mod daemon;
mod api_json;
mod daemon_jobs;
mod daemon_oidc;
#[cfg(test)]
mod doc_drift;
mod exit;
mod lock;
mod native_runtime;
mod output;
mod postgres_backup;
mod problem;
mod request_id;
#[cfg(test)]
mod test_support;
mod webhook;

use anyhow::Result;
use clap::Parser;
use std::process::ExitCode;

use crate::cli::Cli;
use crate::exit::AppExit;
use crate::output::Output;

#[cfg(all(target_env = "musl", feature = "mimalloc-musl"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(not(target_env = "musl"), feature = "jemalloc-gnu"))]
#[global_allocator]
static GLOBAL: jemallocator::Jemalloc = jemallocator::Jemalloc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::from(1)
        }
    }
}

async fn run() -> Result<ExitCode> {
    // Initialize logging. The env-filter is honored (RUST_LOG=info,sovereign=debug).
    // F8 will replace the fmt layer with structured JSON; F2 only needs the
    // binary to boot cleanly so the CLI tests pass.
    sovereign_observability::init();

    // Parse the CLI. clap's `parse()` handles --help, --version, usage errors,
    // and the global flags. The output formatter is built from --format and
    // --no-color (with TTY + NO_COLOR auto-detection).
    let cli = Cli::parse();
    let out = Output::new(cli.effective_format(), cli.no_color);

    // Never emit parsed argv: several commands accept credentials through
    // secrets-safe channels, and future flags must not become log material.

    // Dispatch the subcommand. The Dispatch result carries the exit code;
    // the handler has already printed the success/error envelope.
    Ok(match commands::dispatch(&cli, &out).await {
        commands::Dispatch::Ok => AppExit::Success.into_process(),
        commands::Dispatch::Err(code) => code.into_process(),
    })
}
