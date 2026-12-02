// V0.6 §S2: Let's Encrypt commands.
//
// `sovereign service le issue|renew|dns|timer`.
//
// Caddy already does automatic TLS for the app fleet. These commands
// are for the *system* servers — the operator's own nginx vhosts and
// the phpMyAdmin vhost — which need real Let's Encrypt certificates.
//
// The certbot mechanics live in the `sovereign-le` crate; this module
// is the composition root: it resolves the actor, enforces RBAC,
// audits the change, and wires the issued certificate into the
// service's configuration.

use sovereign_core::domain::{kind, AuditEvent, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_le::certbot::{CertService, Challenge, DnsProvider, IssueRequest};
use sovereign_le::dns::DnsCredentials;

use crate::cli::{DnsCmd, LeCmd};
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Run a Let's Encrypt subcommand.
pub async fn run(
    cmd: &LeCmd,
    out: &Output,
    store: &dyn StoragePort,
    token: Option<&str>,
) -> Dispatch {
    // The actor is resolved before anything else, so every branch
    // below can rely on who is asking.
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

    // The privilege each subcommand needs.
    //
    // Issuing a certificate installs host material: the certificate,
    // a config snippet, and a systemd timer. That is the same
    // privilege as installing a service. Removing the renewal timer
    // removes host material, so it matches removing a service.
    //
    // The read-only subcommands need no privilege.
    let required = match cmd {
        LeCmd::Issue { .. } | LeCmd::Renew { .. } => {
            Some(sovereign_core::rbac::Action::ServiceInstall)
        }
        LeCmd::Dns(DnsCmd::Set { .. }) => Some(sovereign_core::rbac::Action::ServiceInstall),
        LeCmd::UninstallTimer => Some(sovereign_core::rbac::Action::ServiceRemove),
        LeCmd::Timer | LeCmd::Dns(DnsCmd::List) | LeCmd::Certs => None,
    };
    if let Some(required) = required {
        if let Err(e) = sovereign_core::rbac::check(&actor, required) {
            return err(out, AppExit::Generic, &e.to_string());
        }
    }

    match cmd {
        LeCmd::Issue {
            domain,
            service,
            alt_domains,
            staging,
            dns_provider,
            email,
            binary,
        } => {
            // The service and the provider are validated *before* the
            // host check: a usage error is a usage error on every
            // platform, and saying "unsupported host" to a typo would
            // send the operator looking in the wrong place.
            let Some(service) = CertService::parse(service) else {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("unknown service `{service}` (known: nginx, phpmyadmin, caddy)"),
                );
            };
            if let Err(e) = host_supported(out) {
                return e;
            }
            issue(
                out,
                store,
                &actor,
                domain,
                service,
                alt_domains,
                *staging,
                dns_provider.as_deref(),
                email.as_deref(),
                binary.as_deref(),
            )
            .await
        }

        LeCmd::Renew {
            domain,
            all,
            dry_run,
        } => {
            if let Err(e) = host_supported(out) {
                return e;
            }
            // Neither `--domain` nor `--all` means "renew everything
            // certbot knows about", which is what the timer does.
            let _ = all;
            match sovereign_le::certbot::renew(domain.as_deref(), *dry_run).await {
                Ok(output) => {
                    let msg = if *dry_run {
                        format!("dry-run renewal finished:\n{output}")
                    } else {
                        format!("renewal finished:\n{output}")
                    };
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }

        LeCmd::Dns(DnsCmd::Set { provider, token }) => {
            let Some(provider) = DnsProvider::parse(provider) else {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("unknown DNS provider `{provider}` (known: cloudflare, route53)"),
                );
            };
            if token.trim().is_empty() {
                return err(out, AppExit::Usage, "the token is empty");
            }
            let creds = DnsCredentials::new(provider, token.as_str());
            // A malformed token is a usage error, not an upstream
            // failure: the operator typed it wrong, and the message
            // must say what shape it needs.
            if let Err(e) = creds.validate() {
                return err(out, AppExit::Usage, &e.to_string());
            }
            if let Err(e) = host_supported(out) {
                return e;
            }
            match creds.write().await {
                Ok(path) => {
                    audit(
                        store,
                        &actor,
                        "le_dns_set",
                        provider.as_str(),
                        serde_json::json!({
                            "event": "le_dns_set",
                            "provider": provider.as_str(),
                        }),
                    )
                    .await;
                    // The path is reported; the token never is.
                    let msg = format!(
                        "stored the {} DNS-01 credentials in {}",
                        provider.as_str(),
                        path.display()
                    );
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }

        LeCmd::Dns(DnsCmd::List) => {
            for provider in [DnsProvider::Cloudflare, DnsProvider::Route53] {
                let configured = DnsCredentials::is_configured(provider).await;
                let msg = format!(
                    "{}: {}",
                    provider.as_str(),
                    if configured {
                        "configured"
                    } else {
                        "not configured"
                    }
                );
                ok(out, &msg);
            }
            Dispatch::Ok
        }

        LeCmd::Certs => {
            // Read-only: report what certbot holds. certbot owns the
            // lineages, so it is the authority on what exists and
            // when it expires.
            match sovereign_le::certbot::list_certificates().await {
                Ok(output) => {
                    let msg = if output.trim().is_empty() {
                        "certbot manages no certificates".to_string()
                    } else {
                        output.trim_end().to_string()
                    };
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }

        LeCmd::Timer => {
            // Read-only: report whether the timer is installed and
            // enabled.
            match sovereign_le::install::renewal_timer_status().await {
                Ok((installed, enabled)) => {
                    let msg = format!(
                        "{}: installed={installed} enabled={enabled}",
                        sovereign_le::RENEW_TIMER_NAME
                    );
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }

        LeCmd::UninstallTimer => {
            if let Err(e) = host_supported(out) {
                return e;
            }
            match sovereign_le::install::remove_renewal_timer().await {
                Ok(()) => {
                    audit(
                        store,
                        &actor,
                        "le_timer_remove",
                        sovereign_le::RENEW_TIMER_NAME,
                        serde_json::json!({ "event": "le_timer_remove" }),
                    )
                    .await;
                    let msg = format!("removed the {} timer", sovereign_le::RENEW_TIMER_NAME);
                    ok(out, &msg);
                    Dispatch::Ok
                }
                Err(e) => err(out, AppExit::Upstream, &e.to_string()),
            }
        }
    }
}

/// Refuse the command when this host cannot run the Let's Encrypt
/// flow.
///
/// The flow writes to `/etc/nginx/snippets`, `/var/lib/sovereign` and
/// `/etc/systemd/system`, and drives `certbot` and `systemctl`. None
/// of that exists on another platform — and a development machine
/// running Windows would otherwise have `C:\var\lib\sovereign`
/// created under it by an innocent-looking command.
///
/// So the command refuses, with a reason, rather than scattering
/// directories across a filesystem it does not understand.
fn host_supported(out: &Output) -> Result<(), Dispatch> {
    if sovereign_le::is_supported_host() {
        Ok(())
    } else {
        Err(err(out, AppExit::Generic, sovereign_le::UNSUPPORTED_HOST))
    }
}

/// Issue a certificate and install it into the named service.
#[allow(clippy::too_many_arguments)]
async fn issue(
    out: &Output,
    store: &dyn StoragePort,
    actor: &sovereign_core::rbac::Actor,
    domain: &str,
    service: CertService,
    alt_domains: &[String],
    staging: bool,
    dns_provider: Option<&str>,
    email: Option<&str>,
    binary: Option<&str>,
) -> Dispatch {
    let mut req = IssueRequest::new(domain, service);
    req.extra_domains = alt_domains.to_vec();
    req.staging = staging;
    req.email = email.map(|e| e.to_string());

    // DNS-01 is opt-in: it is the only way to issue a wildcard, and
    // it needs provider credentials that HTTP-01 does not.
    if let Some(provider) = dns_provider {
        let Some(provider) = DnsProvider::parse(provider) else {
            return err(
                out,
                AppExit::Usage,
                &format!("unknown DNS provider `{provider}` (known: cloudflare, route53)"),
            );
        };
        let credentials = sovereign_le::credentials_path(provider);
        if !DnsCredentials::is_configured(provider).await {
            return err(
                out,
                AppExit::Usage,
                &format!(
                    "the {} DNS-01 credentials are not configured; run \
                     `sovereign service le dns set --provider {} --token <token>` first",
                    provider.as_str(),
                    provider.as_str()
                ),
            );
        }
        req.challenge = Challenge::Dns01 {
            provider,
            credentials,
        };
    }

    let binary = binary
        .map(|b| b.to_string())
        .unwrap_or_else(sovereign_le::default_binary_path);
    if !sovereign_le::install::is_usable_binary_path(&binary) {
        return err(
            out,
            AppExit::Usage,
            &format!("`{binary}` is not a usable binary path for the renewal timer"),
        );
    }

    match sovereign_le::install::issue_and_install(&req, &binary).await {
        Ok(outcome) => {
            // A certificate on disk is not a certificate in use. For
            // phpMyAdmin the vhost has to be re-rendered with the TLS
            // block, or nginx never loads it.
            let mut vhost_note = None;
            if outcome.service == CertService::PhpMyAdmin {
                let tls = sovereign_systemd::php_vhost::TlsPaths {
                    cert: outcome.paths.fullchain(),
                    key: outcome.paths.privkey(),
                };
                match sovereign_systemd::php_vhost::enable_tls(&outcome.domain, tls).await {
                    Ok(path) => vhost_note = Some(format!("vhost updated: {}", path.display())),
                    Err(e) => {
                        // The certificate exists but is not being
                        // served. That is a failure the operator has
                        // to see — reporting success here would leave
                        // a vhost serving plain HTTP while the
                        // operator believes it is on TLS.
                        return err(
                            out,
                            AppExit::Upstream,
                            &format!(
                                "the certificate was issued ({}), but the phpMyAdmin vhost was not \
                                 updated: {e}",
                                outcome.paths.fullchain().display()
                            ),
                        );
                    }
                }
            }

            audit(
                store,
                actor,
                "le_issue",
                &outcome.domain,
                serde_json::json!({
                    "event": "le_issue",
                    "domain": outcome.domain,
                    "service": outcome.service.as_str(),
                    "staging": outcome.staging,
                }),
            )
            .await;

            let mut msg = format!(
                "issued a certificate for {}{}",
                outcome.domain,
                if outcome.staging {
                    " (staging — not trusted)"
                } else {
                    ""
                }
            );
            msg.push_str(&format!(
                "\n  certificate: {}",
                outcome.paths.fullchain().display()
            ));
            if let Some(snippet) = &outcome.nginx_snippet {
                msg.push_str(&format!("\n  nginx config: {}", snippet.display()));
            }
            msg.push_str(&format!(
                "\n  renewal timer: {}",
                sovereign_le::RENEW_TIMER_NAME
            ));
            if !outcome.reloaded && outcome.service.reload_unit().is_some() {
                msg.push_str("\n  note: the server was NOT reloaded; run `systemctl reload nginx`");
            }
            if let Some(note) = vhost_note {
                msg.push_str(&format!("\n  {note}"));
            }
            ok(out, &msg);
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &e.to_string()),
    }
}

/// Best-effort audit for the Let's Encrypt commands.
async fn audit(
    store: &dyn StoragePort,
    actor: &sovereign_core::rbac::Actor,
    event: &str,
    target: &str,
    payload: serde_json::Value,
) {
    if let Err(e) = store
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_actor_string(),
            kind: kind::SERVICE_CHANGE,
            target: Some(format!("le:{target}")),
            payload,
            policy_decision: None,
        })
        .await
    {
        tracing::warn!(
            event,
            target,
            error = %e,
            "the Let's Encrypt command succeeded but the audit write failed"
        );
    }
}

fn ok(out: &Output, msg: &str) {
    let _ = out.ok(msg);
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env =
            Envelope::<serde_json::Value>::err(code, serde_json::json!({ "error": msg }), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{NewUser, UserRole};
    use std::sync::Arc;

    /// An in-memory control plane with one user of a given role and
    /// an API token for them.
    async fn store_with_token(role: UserRole, scopes: &str) -> (Arc<dyn StoragePort>, String) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("le-rbac-{}-{n}", std::process::id());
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

    /// Issuing a certificate installs host material: the certificate,
    /// a config snippet, and a systemd timer. A Readonly user's token
    /// must be refused before certbot is ever run.
    #[tokio::test]
    async fn a_readonly_token_cannot_issue_a_certificate() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run(
            &LeCmd::Issue {
                domain: "pma.example.com".into(),
                service: "nginx".into(),
                alt_domains: vec![],
                staging: true,
                dns_provider: None,
                email: None,
                binary: None,
            },
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            matches!(d, Dispatch::Err(AppExit::Generic)),
            "a Readonly token must not be able to issue a certificate"
        );
    }

    /// The same gate must apply to renewal and to storing DNS
    /// credentials.
    #[tokio::test]
    async fn a_readonly_token_cannot_renew_or_store_dns_credentials() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        for cmd in [
            LeCmd::Renew {
                domain: None,
                all: true,
                dry_run: false,
            },
            LeCmd::Dns(DnsCmd::Set {
                provider: "cloudflare".into(),
                token: "t".into(),
            }),
            LeCmd::UninstallTimer,
        ] {
            let d = run(&cmd, &out, store.as_ref(), Some(&token)).await;
            assert!(
                matches!(d, Dispatch::Err(AppExit::Generic)),
                "a Readonly token must not be able to run {cmd:?}"
            );
        }
    }

    /// A Readonly user must still be able to *read* the timer status
    /// and the DNS configuration — the gate is on mutation, not on
    /// observation.
    #[tokio::test]
    async fn a_readonly_token_may_still_read_the_le_state() {
        let (store, token) = store_with_token(UserRole::Readonly, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        for cmd in [LeCmd::Timer, LeCmd::Dns(DnsCmd::List)] {
            let d = run(&cmd, &out, store.as_ref(), Some(&token)).await;
            assert!(
                !matches!(d, Dispatch::Err(AppExit::Generic)),
                "a Readonly token must be able to read {cmd:?}"
            );
        }
    }

    /// An unknown DNS provider is a usage error, not a host error —
    /// and it must be caught before the token is written anywhere.
    #[tokio::test]
    async fn an_unknown_dns_provider_is_a_usage_error() {
        let (store, token) = store_with_token(UserRole::Admin, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run(
            &LeCmd::Dns(DnsCmd::Set {
                provider: "dnsmadeeasy".into(),
                token: "t".into(),
            }),
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            matches!(d, Dispatch::Err(AppExit::Usage)),
            "an unknown DNS provider must be a usage error"
        );
    }

    /// An empty token is refused: writing an empty credential would
    /// produce a credentials file that fails at the CA, with a much
    /// less obvious error.
    #[tokio::test]
    async fn an_empty_dns_token_is_refused() {
        let (store, token) = store_with_token(UserRole::Admin, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run(
            &LeCmd::Dns(DnsCmd::Set {
                provider: "cloudflare".into(),
                token: "   ".into(),
            }),
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            matches!(d, Dispatch::Err(AppExit::Usage)),
            "an empty DNS token must be refused"
        );
    }

    /// A Route 53 token without the `access_key_id:secret` colon is
    /// refused.
    ///
    /// REGRESSION: the write path silently dropped the missing half
    /// and wrote an **empty** access key id — a credentials file that
    /// fails at the CA with an error that says nothing about the
    /// cause, hours later, in the middle of a renewal.
    #[tokio::test]
    async fn a_malformed_route53_token_is_a_usage_error() {
        let (store, token) = store_with_token(UserRole::Admin, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run(
            &LeCmd::Dns(DnsCmd::Set {
                provider: "route53".into(),
                token: "AKIA123".into(),
            }),
            &out,
            store.as_ref(),
            Some(&token),
        )
        .await;
        assert!(
            matches!(d, Dispatch::Err(AppExit::Usage)),
            "a malformed Route 53 token must be a usage error"
        );
    }

    /// The CLI must parse the whole `service le` tree.
    #[test]
    fn the_cli_parses_the_le_subcommands() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "sovereign",
            "service",
            "le",
            "issue",
            "--domain",
            "pma.example.com",
            "--service",
            "phpmyadmin",
            "--staging",
        ])
        .expect("the CLI must parse `service le issue`");
        let crate::cli::Cmd::Service { cmd } = cli.cmd.expect("a command") else {
            panic!("expected the service command");
        };
        let crate::cli::ServiceCmd::Le { cmd } = cmd else {
            panic!("expected the le command");
        };
        let crate::cli::LeCmd::Issue {
            domain,
            service,
            staging,
            ..
        } = cmd
        else {
            panic!("expected the issue command");
        };
        assert_eq!(domain, "pma.example.com");
        assert_eq!(service, "phpmyadmin");
        assert!(staging);
    }

    /// On a host that cannot run the flow, the command must refuse
    /// with a reason — not scatter directories across a filesystem it
    /// does not understand.
    ///
    /// The flow writes to `/etc/nginx/snippets`,
    /// `/var/lib/sovereign` and `/etc/systemd/system`. On a Windows
    /// development machine that would mean creating
    /// `C:\var\lib\sovereign` under the drive root.
    #[tokio::test]
    async fn an_unsupported_host_is_refused() {
        if sovereign_le::is_supported_host() {
            // Linux: the flow is supported, so there is nothing to
            // refuse.
            return;
        }
        let (store, token) = store_with_token(UserRole::Admin, "app.deploy").await;
        let out = Output::new(crate::output::Format::Json, true);
        for cmd in [
            LeCmd::UninstallTimer,
            LeCmd::Renew {
                domain: None,
                all: true,
                dry_run: false,
            },
        ] {
            let d = run(&cmd, &out, store.as_ref(), Some(&token)).await;
            assert!(
                matches!(d, Dispatch::Err(AppExit::Generic)),
                "the flow must refuse on an unsupported host: {cmd:?}"
            );
        }
    }

    /// The DNS credentials subcommand must parse too.
    #[test]
    fn the_cli_parses_the_dns_subcommands() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "sovereign",
            "service",
            "le",
            "dns",
            "set",
            "--provider",
            "cloudflare",
            "--token",
            "t",
        ])
        .expect("the CLI must parse `service le dns set`");
        let crate::cli::Cmd::Service { cmd } = cli.cmd.expect("a command") else {
            panic!("expected the service command");
        };
        let crate::cli::ServiceCmd::Le { cmd } = cmd else {
            panic!("expected the le command");
        };
        let crate::cli::LeCmd::Dns(crate::cli::DnsCmd::Set { provider, token }) = cmd else {
            panic!("expected the dns set command");
        };
        assert_eq!(provider, "cloudflare");
        assert_eq!(token, "t");
    }
}
