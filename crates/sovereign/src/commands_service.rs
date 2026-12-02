// V0.6: System service commands. Implements `sovereign service install|remove|status|restart|validate|list`.
//
// Per `docs/phase-0.6.md` §S1, these commands manage the 7 system services
// (nginx, mysql, mariadb, redis, vsftpd, letsencrypt, phpmyadmin) via apt + systemd.

use std::str::FromStr;

use sovereign_core::domain::{kind, AuditEvent, Timestamp};
use sovereign_core::ports::{StoragePort, SystemServicePort};

use crate::cli::ServiceCmd;
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Best-effort audit for host-mutating service commands. The mutation
/// happened in apt/systemd, so a failed audit write is a warning — not
/// a reason to report a successful install as failed.
///
/// `actor` is the resolved actor, so the audit trail says *who*
/// installed the package, not just "cli".
async fn audit(
    store: &dyn StoragePort,
    actor: &sovereign_core::rbac::Actor,
    event: &str,
    svc: &str,
    payload: serde_json::Value,
) {
    if let Err(e) = store
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_actor_string(),
            kind: kind::SERVICE_CHANGE,
            target: Some(format!("service:{svc}")),
            payload,
            policy_decision: None,
        })
        .await
    {
        tracing::warn!(
            service = %svc,
            event,
            error = %e,
            "service {event} succeeded but audit write failed"
        );
    }
}

pub async fn run(
    cmd: &ServiceCmd,
    out: &Output,
    store: &dyn StoragePort,
    token: Option<&str>,
) -> Dispatch {
    // RBAC.
    //
    // The service command mutates the **host** — it apt-installs
    // packages and manages systemd units. It used to have no
    // authorization check at all, so a token with any scope (or
    // none) could install system software.
    //
    // The action depends on the subcommand: installing a service is
    // not the same privilege as restarting one.
    let actor = match sovereign_auth::actor::resolve_actor(token, store).await {
        Ok(a) => a,
        Err(e) => {
            return err(
                out,
                AppExit::Generic,
                &format!("cannot resolve the actor: {e}"),
            )
        }
    };
    let required = match cmd {
        ServiceCmd::Install { .. } => Some(sovereign_core::rbac::Action::ServiceInstall),
        ServiceCmd::Remove { .. } => Some(sovereign_core::rbac::Action::ServiceRemove),
        ServiceCmd::Restart { .. } => Some(sovereign_core::rbac::Action::ServiceRestart),
        // The Let's Encrypt subcommands check their own privileges:
        // some of them are read-only (`dns list`, `timer`) and the
        // rest install host material.
        ServiceCmd::Le { .. } => None,
        // Read-only subcommands need no privilege.
        ServiceCmd::Status { .. } | ServiceCmd::Validate { .. } | ServiceCmd::List => None,
    };
    if let Some(required) = required {
        if let Err(e) = sovereign_core::rbac::check(&actor, required) {
            return err(out, AppExit::Generic, &e.to_string());
        }
    }

    match cmd {
        ServiceCmd::Install {
            kind,
            version,
            no_start,
        } => {
            let kind = match ServiceKind::from_str(kind) {
                Ok(k) => k,
                Err(e) => return err(out, AppExit::Usage, &e.to_string()),
            };
            let svc = sovereign_systemd::adapters::CompositeService::new();
            let spec = sovereign_core::domain::service::ServiceInstallSpec {
                kind,
                version: version.clone(),
                no_start: *no_start,
            };
            match svc.install(&spec).await {
                Ok(result) => {
                    audit(
                        store,
                        &actor,
                        "install",
                        &result.kind.to_string(),
                        serde_json::json!({
                            "event": "install",
                            "version": result.version.clone(),
                            "no_start": no_start,
                        }),
                    )
                    .await;
                    let msg = format!("installed {} {}", result.kind, result.version);
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
        ServiceCmd::Remove { kind, purge } => {
            let kind = match ServiceKind::from_str(kind) {
                Ok(k) => k,
                Err(e) => return err(out, AppExit::Usage, &e.to_string()),
            };
            let svc = sovereign_systemd::adapters::CompositeService::new();
            let spec = sovereign_core::domain::service::ServiceRemoveSpec {
                kind,
                purge_config: *purge,
            };
            match svc.remove(&spec).await {
                Ok(()) => {
                    audit(
                        store,
                        &actor,
                        "remove",
                        &kind.to_string(),
                        serde_json::json!({
                            "event": "remove",
                            "purge_config": purge,
                        }),
                    )
                    .await;
                    let msg = format!("removed {kind}");
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
        ServiceCmd::Status { kind } => {
            let svc = sovereign_systemd::adapters::CompositeService::new();
            if kind == "all" {
                match svc.list_all().await {
                    Ok(statuses) => {
                        for s in &statuses {
                            let msg = format!(
                                "{}: installed={} active={}",
                                s.kind, s.installed, s.active
                            );
                            ok(out, &msg);
                        }
                        Dispatch::Ok
                    }
                    Err(e) => err(out, AppExit::Upstream, &e.to_string()),
                }
            } else {
                let kind = match ServiceKind::from_str(kind) {
                    Ok(k) => k,
                    Err(e) => return err(out, AppExit::Usage, &e.to_string()),
                };
                match svc.status(kind).await {
                    Ok(status) => {
                        let msg = format!("{status:?}");
                        ok(out, &msg);
                        Dispatch::Ok
                    }
                    Err(e) => err(out, AppExit::Upstream, &e.to_string()),
                }
            }
        }
        ServiceCmd::Restart { kind } => {
            let kind = match ServiceKind::from_str(kind) {
                Ok(k) => k,
                Err(e) => return err(out, AppExit::Usage, &e.to_string()),
            };
            let svc = sovereign_systemd::adapters::CompositeService::new();
            match svc.restart(kind).await {
                Ok(()) => {
                    audit(
                        store,
                        &actor,
                        "restart",
                        &kind.to_string(),
                        serde_json::json!({ "event": "restart" }),
                    )
                    .await;
                    let msg = format!("restarted {kind}");
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
        ServiceCmd::Validate { kind } => {
            let kind = match ServiceKind::from_str(kind) {
                Ok(k) => k,
                Err(e) => return err(out, AppExit::Usage, &e.to_string()),
            };
            let svc = sovereign_systemd::adapters::CompositeService::new();
            match svc.validate_config(kind).await {
                Ok(()) => {
                    let msg = format!("config ok: {kind}");
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
        ServiceCmd::List => {
            let svc = sovereign_systemd::adapters::CompositeService::new();
            match svc.list_all().await {
                Ok(statuses) => {
                    for s in &statuses {
                        let msg =
                            format!("{}: installed={} active={}", s.kind, s.installed, s.active);
                        ok(out, &msg);
                    }
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
        ServiceCmd::Le { cmd } => {
            return crate::commands_le::run(cmd, out, store, token).await;
        }
    }
}

use sovereign_core::domain::service::ServiceKind;

fn ok(out: &Output, msg: &str) {
    let _ = out.ok(msg);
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

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{NewUser, Timestamp, UserRole};
    use std::sync::Arc;

    /// An in-memory control plane with one user of a given role and
    /// an API token for them.
    async fn store_with_token(role: UserRole, scopes: &str) -> (Arc<dyn StoragePort>, String) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("svc-rbac-{}-{n}", std::process::id());
        let state = sovereign_storage_sqlite::SqliteState::open_in_memory_named(&name)
            .await
            .expect("open in-memory");
        let store: Arc<dyn StoragePort> = Arc::new(state);
        let user = store
            .create_user(NewUser {
                email: format!("u{n}@example.com"),
                role,
            })
            .await
            .expect("create user");
        let (raw, hash) = sovereign_auth::token::generate_token();
        store
            .create_api_token(user.id, "t", &hash, scopes, Timestamp::now(), None)
            .await
            .expect("create token");
        (store, raw)
    }

    /// REGRESSION: `sovereign service install` mutates the **host** —
    /// it apt-installs packages and manages systemd units — and it had
    /// no authorization check at all. A Readonly user's token must be
    /// refused before anything is installed.
    ///
    /// The check runs *before* the adapter is touched, so the refusal
    /// is observable without a real apt/systemd on the test host.
    #[tokio::test]
    async fn a_readonly_token_cannot_install_a_service() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run(
            &ServiceCmd::Install {
                kind: "nginx".into(),
                version: None,
                no_start: true,
            },
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            matches!(d, Dispatch::Err(AppExit::Generic)),
            "a Readonly token must not be able to install a service"
        );
    }

    /// The same gate must apply to remove and restart.
    #[tokio::test]
    async fn a_readonly_token_cannot_remove_or_restart_a_service() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        for cmd in [
            ServiceCmd::Remove {
                kind: "nginx".into(),
                purge: false,
            },
            ServiceCmd::Restart {
                kind: "nginx".into(),
            },
        ] {
            let d = run(&cmd, &out, store.as_ref(), Some(&token)).await;
            assert!(
                matches!(d, Dispatch::Err(AppExit::Generic)),
                "a Readonly token must not be able to run {cmd:?}"
            );
        }
    }

    /// A Readonly user must still be able to *read* the service
    /// status — the gate is on mutation, not on observation.
    #[tokio::test]
    async fn a_readonly_token_may_still_read_the_service_status() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        // `status` probes the host; the result is either a status or
        // an upstream error, but it must NOT be an authorization
        // refusal.
        let d = run(
            &ServiceCmd::Status {
                kind: "nginx".into(),
            },
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            !matches!(d, Dispatch::Err(AppExit::Generic)),
            "a Readonly token must be allowed to read the service status"
        );
    }
}
