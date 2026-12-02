// F6 & F10: The `sovereign domain` subcommand tree (Phases 09.2 & 09.3).
//
// Commands:
//   - `sovereign domain add <host> --app <APP> [--timeout-secs N] [--rate-limit-rps N] [--rate-limit-burst N]`
//     Writes domain row UNVERIFIED with a random verification token.
//     The reconciler derive step excludes unverified domains.
//   - `sovereign domain verify <host> [--method <manual|dns-txt|http-01>]`
//     Verifies domain ownership and unlocks reconciler routing.
//   - `sovereign domain show <host>`
//     Displays verification status, method, timestamps, and policy.
//   - `sovereign domain list --app <APP>`
//     Lists domains for an app.

use std::sync::Arc;

use anyhow::Context;
use sovereign_core::domain::NewDomain;
use sovereign_core::ports::StoragePort;
use sovereign_core::use_cases::domain_verify::verify_domain;
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::DomainCmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Run the `domain` subcommand.
#[instrument(skip(out))]
pub async fn run(cmd: &DomainCmd, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!(
                    "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                    db_path.display()
                ),
            );
        }
    };

    match cmd {
        DomainCmd::Add {
            hostname,
            app,
            timeout_secs,
            rate_limit_rps,
            rate_limit_burst,
        } => {
            if app.is_empty() {
                return err(out, AppExit::Usage, "domain add requires --app <NAME>");
            }
            if hostname.trim().is_empty() {
                return err(out, AppExit::Usage, "domain add requires a non-empty hostname");
            }
            if let Some(t) = *timeout_secs {
                if !(1..=3600).contains(&t) {
                    return err(out, AppExit::Usage, "timeout_secs must be between 1 and 3600");
                }
            }
            if let Some(rps) = *rate_limit_rps {
                if !(1..=100000).contains(&rps) {
                    return err(out, AppExit::Usage, "rate_limit_rps must be between 1 and 100000");
                }
            }

            let app_row = match storage.get_app_by_name(app).await.context("lookup app") {
                Ok(Some(a)) => a,
                Ok(None) => return err(out, AppExit::Usage, &format!("no app named `{app}`")),
                Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
            };

            run_add(
                &storage,
                &app_row.name,
                app_row.id,
                hostname.trim(),
                *timeout_secs,
                *rate_limit_rps,
                *rate_limit_burst,
                out,
            )
            .await
        }
        DomainCmd::List { app } => {
            if app.is_empty() {
                return err(out, AppExit::Usage, "domain list requires --app <NAME>");
            }
            let app_row = match storage.get_app_by_name(app).await.context("lookup app") {
                Ok(Some(a)) => a,
                Ok(None) => return err(out, AppExit::Usage, &format!("no app named `{app}`")),
                Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
            };
            run_list(&storage, app_row.id, out).await
        }
        DomainCmd::Verify { hostname, method } => {
            run_verify(&storage, hostname.trim(), method.trim(), out).await
        }
        DomainCmd::Show { hostname } => run_show(&storage, hostname.trim(), out).await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_add(
    storage: &Arc<dyn StoragePort>,
    app_name: &str,
    app_id: sovereign_core::domain::AppId,
    host: &str,
    timeout_secs: Option<u32>,
    rate_limit_rps: Option<u32>,
    rate_limit_burst: Option<u32>,
    out: &Output,
) -> Dispatch {
    let token = uuid::Uuid::new_v4().to_string().replace('-', "");
    let new = NewDomain {
        app_id,
        hostname: host.to_string(),
        verification_token: Some(token.clone()),
        route_timeout_secs: timeout_secs,
        rate_limit_rps,
        rate_limit_burst,
    };

    let stored = match storage.add_domain(new, "cli").await {
        Ok(d) => d,
        Err(e) => return err(out, AppExit::Generic, &format!("storage add_domain failed: {e}")),
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("Domain `{host}` registered for app `{app_name}` (unverified)."));
        let _ = out.text("");
        let _ = out.text("To verify domain ownership and activate routing, run:");
        let _ = out.text(&format!("  sovereign domain verify {host} --method manual"));
        let _ = out.text("or configure a DNS TXT record:");
        let _ = out.text(&format!("  _sovereign-challenge.{host} = {token}"));
        let _ = out.text(&format!("and run: sovereign domain verify {host} --method dns-txt"));
        let _ = out.text("");
        let _ = out.text("The reconciler will automatically apply the route once verified.");
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "app": app_name,
            "hostname": host,
            "domain_id": stored.id,
            "verified": false,
            "verification_token": token,
            "route_timeout_secs": timeout_secs,
            "rate_limit_rps": rate_limit_rps,
            "rate_limit_burst": rate_limit_burst,
        }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn run_verify(
    storage: &Arc<dyn StoragePort>,
    host: &str,
    method: &str,
    out: &Output,
) -> Dispatch {
    match verify_domain(storage.as_ref(), None, None, host, method, "cli").await {
        Ok(d) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.text(&format!(
                    "Domain `{host}` verified successfully via method `{method}`."
                ));
                let _ = out.text("The route will be applied on the next reconciler tick.");
            } else {
                let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "hostname": host,
                    "verified": true,
                    "verification_method": d.verification_method,
                    "verified_at": d.verified_at,
                }));
                let _ = out.success(&env);
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Generic, &format!("domain verification failed: {e}")),
    }
}

async fn run_show(storage: &Arc<dyn StoragePort>, host: &str, out: &Output) -> Dispatch {
    match storage.get_domain_by_hostname(host).await {
        Ok(Some(d)) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.text(&format!("Domain:        {}", d.hostname));
                let _ = out.text(&format!("ID:            {}", d.id));
                let _ = out.text(&format!("Verified:      {}", d.is_verified()));
                if let Some(ref m) = d.verification_method {
                    let _ = out.text(&format!("Method:        {}", m));
                }
                if let Some(ref v) = d.verified_at {
                    let _ = out.text(&format!("Verified At:   unix:{}", v.as_secs()));
                }
                if let Some(ref tok) = d.verification_token {
                    let _ = out.text(&format!("Challenge:     {}", tok));
                }
                let _ = out.text(&format!("TLS Status:    {}", d.tls_status));
                if let Some(t) = d.route_timeout_secs {
                    let _ = out.text(&format!("Timeout:       {}s", t));
                }
                if let (Some(rps), Some(burst)) = (d.rate_limit_rps, d.rate_limit_burst) {
                    let _ = out.text(&format!("Rate Limit:    {} rps (burst {})", rps, burst));
                }
            } else {
                let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "id": d.id,
                    "hostname": d.hostname,
                    "app_id": d.app_id,
                    "verified": d.is_verified(),
                    "verified_at": d.verified_at,
                    "verification_method": d.verification_method,
                    "verification_token": d.verification_token,
                    "tls_status": d.tls_status,
                    "route_timeout_secs": d.route_timeout_secs,
                    "rate_limit_rps": d.rate_limit_rps,
                    "rate_limit_burst": d.rate_limit_burst,
                    "created_at": d.created_at,
                }));
                let _ = out.success(&env);
            }
            Dispatch::Ok
        }
        Ok(None) => err(out, AppExit::Usage, &format!("domain `{host}` not found")),
        Err(e) => err(out, AppExit::Generic, &format!("storage error: {e}")),
    }
}

async fn run_list(
    storage: &Arc<dyn StoragePort>,
    app_id: sovereign_core::domain::AppId,
    out: &Output,
) -> Dispatch {
    let domains = match storage.list_domains(app_id).await {
        Ok(d) => d,
        Err(e) => return err(out, AppExit::Generic, &format!("list_domains: {e}")),
    };
    if out.format() == crate::output::Format::Text {
        if domains.is_empty() {
            let _ = out.text("no hostnames registered for this app");
        } else {
            let _ = out.text("HOSTNAME                       VERIFIED  METHOD    TLS_STATUS  CREATED");
            for d in &domains {
                let _ = out.text(&format!(
                    "{:<30} {:<9} {:<9} {:<11} unix:{}",
                    d.hostname,
                    if d.is_verified() { "yes" } else { "no" },
                    d.verification_method.as_deref().unwrap_or("-"),
                    d.tls_status,
                    d.created_at.as_secs()
                ));
            }
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "domains": domains.iter().map(|d| serde_json::json!({
                "id": d.id,
                "hostname": d.hostname,
                "verified": d.is_verified(),
                "verification_method": d.verification_method,
                "tls_status": d.tls_status,
                "route_timeout_secs": d.route_timeout_secs,
                "rate_limit_rps": d.rate_limit_rps,
                "rate_limit_burst": d.rate_limit_burst,
                "created_at": d.created_at,
            })).collect::<Vec<_>>(),
        }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env = Envelope::<serde_json::Value>::err(code, serde_json::json!({"error": msg}), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}