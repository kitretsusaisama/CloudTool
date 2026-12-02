// F2: Subcommand handlers.
// Every subcommand in `cli::Cmd` has a `dispatch` function here. F2 wires the
// 10 V0 subcommands as stubs (they print "not yet implemented" or the
// `--dry-run` "would do X" line and return). F3+ replaces each stub with
// the real implementation.

use crate::cli::{BackupCmd, Cli, Cmd, DomainCmd, SecretCmd, UpdateCmd};
use crate::exit::AppExit;
use crate::output::{Envelope, Output};
use serde::Serialize;

use crate::commands_init;
use crate::commands_login;
use crate::commands_build;

/// The result of dispatching a subcommand. The exit code is set by the
/// top-level `main`, not by the handler.
pub enum Dispatch {
    /// The command succeeded; the `i32` is the process exit code (0).
    Ok,
    /// The command printed an error envelope; the `AppExit` is the
    /// process exit code to use.
    Err(AppExit),
}

/// Dispatch a parsed CLI to the right handler. Async because F4's
/// `deploy` use case hits the storage + Docker runtime, which are
/// both async. F2's stubs are still synchronous; the `.await` on
/// the future is a no-op for them.
#[allow(unused_variables)] // the destructured fields below are not used here; the real handler re-destructures from cmd.
pub async fn dispatch(cli: &Cli, out: &Output) -> Dispatch {
    let Some(cmd) = &cli.cmd else {
        // No subcommand: print the friendly first-run message.
        if matches!(out.format(), crate::output::Format::Text) {
            let _ = out.text(&format!(
                "sovereign {} — run `sovereign --help` to get started",
                env!("CARGO_PKG_VERSION")
            ));
        } else {
            let env = Envelope::<NoData>::ok(NoData {});
            let _ = out.success(&env);
        }
        return Dispatch::Ok;
    };

    match cmd {
        _ if cli.dry_run => {
            // Import dry-run performs full encrypted-bundle and restored-DB
            // validation, but stages or writes nothing to the destination.
            if matches!(cmd, Cmd::Dr { cmd: crate::cli::DrCmd::Import { .. } }) {
                return crate::commands_dr::dry_run_import(cmd, out).await;
            }
            if matches!(cmd, Cmd::Dr { cmd: crate::cli::DrCmd::Export { .. } }) {
                return crate::commands_dr::dry_run_export(cmd, out).await;
            }
            // `--dry-run` is honoured centrally, before any handler
            // runs. Before this existed the flag was parsed and then
            // ignored: `sovereign deploy --dry-run` performed a real
            // deploy and `sovereign rollback api --dry-run` performed a
            // real rollback. A dry run that mutates the host is worse
            // than no dry run at all.
            //
            // The rule is deliberately conservative: only commands
            // that *mutate* are intercepted. Read-only commands
            // (`status`, `logs`, `doctor`, `list`) are unaffected —
            // there is nothing to preview, and running them is safe.
            match dry_run_plan(cmd) {
                Some(plan) => {
                    if matches!(out.format(), crate::output::Format::Text) {
                        let _ = out.text(&format!("would {plan}"));
                        let _ = out.text("(dry run: nothing was changed)");
                    } else {
                        let request = dry_run_request(cmd, &plan);
                        let env = Envelope::<DryRunData>::ok(DryRunData {
                            dry_run: true,
                            would: plan,
                            request,
                        });
                        let _ = out.success(&env);
                    }
                    Dispatch::Ok
                }
                // Read-only command: run it for real.
                None => dispatch_inner(cli, cmd, out).await,
            }
        }
        _ => dispatch_inner(cli, cmd, out).await,
    }
}

/// Describe what a mutating command *would* do, or `None` when the
/// command is read-only and therefore safe to run under `--dry-run`.
///
/// Every mutating command must be listed here. A new mutating
/// subcommand that is not listed would run for real under
/// `--dry-run` — the exact bug this gate exists to prevent — so the
/// list is exhaustive by construction: anything not matched falls
/// through to the read-only branch, and the match arms are grouped
/// by command family so a reviewer can see at a glance what is
/// covered.
fn dry_run_request(cmd: &Cmd, description: &str) -> serde_json::Value {
    // No deploy-submit HTTP endpoint exists in this release. Deployment is
    // intentionally represented as a local durable-job operation rather
    // than inventing a daemon route that does not exist.
    match cmd {
        Cmd::Deploy { app, image, strategy, wait, watch, server, native_binary, native_exec_start, policy_warn_allow, .. } => {
            let strategy = match strategy {
                crate::cli::Strategy::BlueGreen => "bluegreen",
                crate::cli::Strategy::Recreate => "recreate",
            };
            serde_json::json!({
                "schema_version": 1,
                "transport": "local",
                "operation": "deployment.submit",
                "body": {
                    "app": app,
                    "image": image,
                    "strategy": strategy,
                    "wait": wait,
                    "watch": watch,
                    "server": server,
                    "native_binary": native_binary,
                    "native_exec_start": native_exec_start,
                    "policy_warn_allow": policy_warn_allow
                }
            })
        }
        Cmd::Preview { cmd: crate::cli::PreviewCmd::Enable { app, domain_suffix, max_live, ttl_hours, with_secrets } } => serde_json::json!({
            "schema_version": 1, "transport": "local", "operation": "preview.policy.enable",
            "body": { "app": app, "domain_suffix": domain_suffix, "max_live": max_live, "ttl_hours": ttl_hours, "with_secrets": with_secrets }
        }),
        Cmd::Preview { cmd: crate::cli::PreviewCmd::Disable { app, destroy_now } } => serde_json::json!({
            "schema_version": 1, "transport": "local", "operation": "preview.policy.disable",
            "body": { "app": app, "destroy_now": destroy_now }
        }),
        Cmd::Preview { cmd: crate::cli::PreviewCmd::Create { app, branch, commit, hostname, with_secrets, ttl_hours } } => serde_json::json!({
            "schema_version": 1, "transport": "local", "operation": "preview.create",
            "body": { "app": app, "branch": branch, "commit": commit, "hostname": hostname, "with_secrets": with_secrets, "ttl_hours": ttl_hours }
        }),
        Cmd::Preview { cmd: crate::cli::PreviewCmd::Destroy { target, app } } => serde_json::json!({
            "schema_version": 1, "transport": "local", "operation": "preview.destroy",
            "body": { "target": target, "app": app }
        }),
        _ => serde_json::json!({
            "schema_version": 1,
            "transport": "local",
            "operation": "operator.mutation.preview",
            "description": description
        }),
    }
}

fn dry_run_plan(cmd: &Cmd) -> Option<String> {
    match cmd {
        // --- database maintenance ---
        Cmd::Db { cmd: crate::cli::DbCmd::Compact { .. } } => Some(
            "compact the SQLite database using a verified offline atomic replacement".into(),
        ),
        Cmd::Db { cmd: crate::cli::DbCmd::Size { .. } } | Cmd::Audit { .. } => return None,

        // --- app lifecycle ---
        Cmd::Deploy { app, image, .. } => Some(format!(
            "deploy {} with image {}",
            app.as_deref().unwrap_or("<current app.yaml>"),
            image.as_deref().unwrap_or("<app.image_ref>")
        )),
        Cmd::Rollback { app, to, .. } => Some(match to {
            Some(id) => format!("roll back {app} to deployment {id}"),
            None => format!("roll back {app} to the previous healthy deployment"),
        }),
        Cmd::Optimize { app, apply } => Some(format!(
            "{} resource limits for {app}",
            if *apply { "apply" } else { "recommend" }
        )),

        // --- orchestrator work ---
        // The four operator edges are the only job commands with an effect.
        // `list`, `status` and `wait` read the durable record and change
        // nothing, so they run for real under `--dry-run` like any other
        // read; a `--dry-run` that refused to answer "what is running?"
        // would be worse than no flag.
        Cmd::Job { cmd } => Some(match cmd {
            crate::cli::JobCmd::Cancel { id } => {
                format!("ask job {id} to stop at its next step boundary")
            }
            crate::cli::JobCmd::Approve { id } => format!("approve job {id} so it may be claimed"),
            crate::cli::JobCmd::Resume { id } => format!("requeue the parked job {id}"),
            crate::cli::JobCmd::Close { id } => format!("close the parked job {id} without running it"),
            crate::cli::JobCmd::List { .. }
            | crate::cli::JobCmd::Status { .. }
            | crate::cli::JobCmd::Wait { .. } => return None,
        }),

        // --- secrets & backups ---
        Cmd::Secret { cmd } => Some(match cmd {
            SecretCmd::Set { key, app } => format!("set secret {key} on {app}"),
            SecretCmd::Rotate { key, app } => format!("rotate secret {key} on {app}"),
            SecretCmd::List { .. } => return None,
        }),
        Cmd::Backup { cmd } => Some(match cmd {
            BackupCmd::Create { app } => format!("create a backup of {}", app.as_deref().unwrap_or("state")),
            BackupCmd::Restore { backup_id, to, .. } => {
                format!("restore backup {backup_id} to {}", to.as_deref().unwrap_or("live"))
            }
            BackupCmd::Prune {
                keep_last,
                older_than,
                ..
            } => format!("prune backups (keep_last={keep_last:?}, older_than={older_than:?})"),
            BackupCmd::List | BackupCmd::Verify { .. } => return None,
        }),

        // --- routing ---
        Cmd::Domain { cmd } => Some(match cmd {
            DomainCmd::Add { hostname, app, .. } => format!("route {hostname} to {app}"),
            DomainCmd::List { .. } | DomainCmd::Verify { .. } | DomainCmd::Show { .. } => return None,
        }),

        // --- system services ---
        Cmd::Service { cmd } => Some(match cmd {
            crate::cli::ServiceCmd::Install { kind, .. } => format!("install the {kind} service"),
            crate::cli::ServiceCmd::Remove { kind, .. } => format!("remove the {kind} service"),
            crate::cli::ServiceCmd::Restart { kind } => format!("restart the {kind} service"),
            crate::cli::ServiceCmd::Le { cmd } => match cmd {
                crate::cli::LeCmd::Issue {
                    domain, service, ..
                } => {
                    format!("issue a certificate for {domain} and install it in {service}")
                }
                crate::cli::LeCmd::Renew {
                    domain, dry_run: _, ..
                } => format!(
                    "renew the certificate for {}",
                    domain.as_deref().unwrap_or("every domain")
                ),
                crate::cli::LeCmd::Dns(crate::cli::DnsCmd::Set { provider, .. }) => {
                    format!("store the {provider} DNS-01 credentials")
                }
                crate::cli::LeCmd::UninstallTimer => {
                    format!("remove the {} timer", sovereign_le::RENEW_TIMER_NAME)
                }
                // Read-only: there is nothing to preview.
                crate::cli::LeCmd::Dns(crate::cli::DnsCmd::List)
                | crate::cli::LeCmd::Timer
                | crate::cli::LeCmd::Certs => return None,
            },
            crate::cli::ServiceCmd::Status { .. }
            | crate::cli::ServiceCmd::Validate { .. }
            | crate::cli::ServiceCmd::List => return None,
        }),

        // --- identity ---
        Cmd::User { cmd } => Some(match cmd {
            crate::cli::UserCmd::Add { email, role, .. } => {
                format!("add user {email} with role {role}")
            }
            crate::cli::UserCmd::Disable { email } => format!("disable user {email}"),
            crate::cli::UserCmd::Enable { email } => format!("enable user {email}"),
            crate::cli::UserCmd::Unlock { email } => format!("unlock user {email}"),
            crate::cli::UserCmd::SetPassword { email } => {
                format!("set the password for user {email}")
            }
            crate::cli::UserCmd::List { .. } | crate::cli::UserCmd::Whoami => return None,
        }),
        Cmd::Token { cmd } => Some(match cmd {
            crate::cli::TokenCmd::Create { name, scopes, .. } => {
                format!("create token {name} with scopes {scopes}")
            }
            crate::cli::TokenCmd::Revoke { name } => format!("revoke token {name}"),
            crate::cli::TokenCmd::List => return None,
        }),

        // --- notifications ---
        Cmd::Notify { cmd } => Some(match cmd {
            crate::cli::NotifyCmd::Channel { cmd } => match cmd {
                crate::cli::NotifyChannelCmd::Add { label, kind, .. } => {
                    format!("add the {} channel {label}", kind.as_str())
                }
                crate::cli::NotifyChannelCmd::Remove { id } => {
                    format!("disable notification channel {id}")
                }
                crate::cli::NotifyChannelCmd::Test { id, .. } => {
                    format!("send a test event through channel {id}")
                }
                crate::cli::NotifyChannelCmd::List => return None,
            },
        }),

        // --- self-update ---
        Cmd::Update { cmd } => Some(match cmd {
            UpdateCmd::Apply { .. } => "download and install the latest release".to_string(),
            UpdateCmd::Rollback { .. } => "restore the previous binary version".to_string(),
            UpdateCmd::Pin { version } => format!("hold this host at {version}"),
            UpdateCmd::Unpin => "release the version pin and follow the channel".to_string(),
            UpdateCmd::Policy { cmd } => match cmd {
                crate::cli::PolicyCmd::Show => return None,
                crate::cli::PolicyCmd::Set { .. } => {
                    "change what this host is allowed to follow".to_string()
                }
            },
            UpdateCmd::Check { .. } | UpdateCmd::History { .. } => return None,
        }),

        // --- chatops & daemon ---
        Cmd::Chatops { cmd } => Some(match cmd {
            crate::cli::ChatopsCmd::Init { user } => {
                format!("generate a Telegram binding code for {user}")
            }
            crate::cli::ChatopsCmd::Revoke { user } => {
                format!("revoke the Telegram binding for {user}")
            }
            crate::cli::ChatopsCmd::Start { .. } => {
                "start the Telegram poller (a long-running process)".to_string()
            }
            crate::cli::ChatopsCmd::Bindings => return None,
        }),
        Cmd::Daemon { cmd } => Some(match cmd {
            crate::cli::DaemonCmd::Install { unit_name } => {
                format!("install the {unit_name} systemd unit")
            }
            crate::cli::DaemonCmd::Start { .. } => {
                "start the daemon (a long-running process)".to_string()
            }
            crate::cli::DaemonCmd::Status | crate::cli::DaemonCmd::Logs { .. } => return None,
        }),

        // --- app registration ---
        Cmd::App { cmd } => match cmd {
            crate::cli::AppCmd::Create { name, .. } => {
                Some(format!("register the app {}", name.as_deref().unwrap_or("<name>")))
            }
            crate::cli::AppCmd::Set { name, .. } => Some(format!("update the registration of {name}")),
            crate::cli::AppCmd::Config { cmd } => match cmd {
                crate::cli::AppConfigCmd::Set { app, .. } => {
                    Some(format!("update the runtime isolation config of {app}"))
                }
                crate::cli::AppConfigCmd::Show { .. } => None,
            },
            crate::cli::AppCmd::List { .. } => None,
        },

        Cmd::Preview { cmd } => match cmd {
            crate::cli::PreviewCmd::Enable { app, .. } => {
                Some(format!("enable preview environments for {app}"))
            }
            crate::cli::PreviewCmd::Disable { app, .. } => {
                Some(format!("disable preview environments for {app}"))
            }
            crate::cli::PreviewCmd::Create { app, .. } => {
                Some(format!("create preview environment for {app}"))
            }
            crate::cli::PreviewCmd::Destroy { target, .. } => {
                Some(format!("destroy preview environment {target}"))
            }
            crate::cli::PreviewCmd::List { .. } => None,
        },

        // --- git sources ---
        // `add` and `remove` mutate the git_source record; `list` and `sync` do not
        // (`sync` observes remote state and updates last_observed_commit, but mutates no infrastructure).
        Cmd::Source { cmd } => match cmd {
            crate::cli::SourceCmd::Add { app, repo_url, .. } => {
                Some(format!("attach git source {repo_url} to {app}"))
            }
            crate::cli::SourceCmd::Remove { app } => {
                Some(format!("remove git source from {app}"))
            }
            crate::cli::SourceCmd::List { .. } | crate::cli::SourceCmd::Sync { .. } => None,
        },

        // --- hosting control plane ---
        Cmd::Phpmyadmin { cmd } => Some(match cmd {
            crate::cli::PhpmyadminCmd::Link { app, user, .. } => {
                format!("link a phpMyAdmin vhost for {app} to {user}")
            }
            crate::cli::PhpmyadminCmd::Status => return None,
            crate::cli::PhpmyadminCmd::Unlink { app, user } => {
                format!("remove the phpMyAdmin vhost for {app} ({user})")
            }
        }),
        Cmd::Ftp { cmd } => Some(match cmd {
            crate::cli::FtpCmd::Grant {
                app,
                user,
                ttl_hours,
            } => {
                format!("grant an FTP jail for {app} to {user} (valid {ttl_hours}h)")
            }
            crate::cli::FtpCmd::List => return None,
            crate::cli::FtpCmd::Revoke { app, user } => {
                format!("revoke the FTP jail for {app} ({user})")
            }
        }),

        // --- server commands ---
        Cmd::Server { cmd } => match cmd {
            crate::cli::ServerCmd::Add { spec, .. } => {
                Some(format!("add server from spec {spec}"))
            }
            crate::cli::ServerCmd::Drain { hostname } => {
                Some(format!("drain server {hostname}"))
            }
            crate::cli::ServerCmd::Undrain { hostname } => {
                Some(format!("undrain server {hostname}"))
            }
            crate::cli::ServerCmd::Remove { hostname, destroy } => {
                Some(if *destroy {
                    format!("destroy VM and remove server {hostname}")
                } else {
                    format!("remove server {hostname}")
                })
            }
            crate::cli::ServerCmd::Stop { hostname, app_id, deployment_id, timeout_seconds } => Some(format!(
                "stop deployment {deployment_id} for app {app_id} on server {hostname} (timeout {timeout_seconds}s)"
            )),
            crate::cli::ServerCmd::Inspect { hostname, app_id, deployment_id } => Some(format!(
                "inspect deployment {deployment_id} for app {app_id} on server {hostname} through the remote agent"
            )),
            crate::cli::ServerCmd::Logs { hostname, app_id, deployment_id, lines } => Some(format!(
                "fetch up to {lines} log lines for deployment {deployment_id} of app {app_id} from server {hostname}"
            )),
            crate::cli::ServerCmd::List
            | crate::cli::ServerCmd::Status { .. }
            | crate::cli::ServerCmd::Versions => None,
        },

        // --- cloud commands ---
        Cmd::Cloud { cmd } => match cmd {
            crate::cli::CloudCmd::Auth { cmd } => match cmd {
                crate::cli::CloudAuthCmd::Set { provider, .. } => {
                    Some(format!("set the cloud credential for {provider}"))
                }
                crate::cli::CloudAuthCmd::Clear { provider, .. } => {
                    Some(format!("clear the cloud credential for {provider}"))
                }
                crate::cli::CloudAuthCmd::Show { .. } => None,
            },
            crate::cli::CloudCmd::Create { provider, region, size, label } => {
                Some(format!("create a {size} VM in {region} on {provider} labelled {label}"))
            }
            crate::cli::CloudCmd::Destroy { provider, vm_id } => {
                Some(format!("destroy VM {vm_id} on {provider}"))
            }
            crate::cli::CloudCmd::Providers
            | crate::cli::CloudCmd::Ls { .. }
            | crate::cli::CloudCmd::Pricing { .. }
            | crate::cli::CloudCmd::Regions { .. } => None,
        },

        // --- read-only commands: safe to run for real ---
        Cmd::Init { .. }
        | Cmd::Login { .. }
        | Cmd::Logs { .. }
        | Cmd::Status { .. }
        | Cmd::Deployment { .. }
        | Cmd::Doctor { .. }
        | Cmd::Validate { .. }
        | Cmd::Completions { .. }
        | Cmd::Man { .. }
        | Cmd::Version
        | Cmd::Ui { .. }
        | Cmd::Tui { .. }
        | Cmd::Agent { .. }
        | Cmd::Bench { .. }
        | Cmd::Build { .. }
        | Cmd::Dev { .. }
        | Cmd::Explain { .. }
        | Cmd::Mcp { .. }
        | Cmd::Ha { .. } => None,
        Cmd::Exec { app, argv, timeout, .. } => Some(format!(
            "execute {:?} in {} with timeout {}s (dry-run: no command is run)",
            argv, app, timeout
        )),
        Cmd::Policy { cmd } => match cmd {
            crate::cli::RegoPolicyCmd::List | crate::cli::RegoPolicyCmd::Templates => None,
            crate::cli::RegoPolicyCmd::Check { app, env } => Some(format!("evaluate and audit policy for app {app} in {env}")),
            crate::cli::RegoPolicyCmd::CheckBucket { app, env, bucket, acl } => Some(format!("evaluate and audit bucket configuration policy for {bucket} ({acl}) on app {app} in {env}")),
            crate::cli::RegoPolicyCmd::Install { path, id } => Some(format!("install Rego policy pack from {}", path.display())),
            crate::cli::RegoPolicyCmd::Enable { pack } => Some(format!("enable policy pack {pack}")),
            crate::cli::RegoPolicyCmd::Disable { pack } => Some(format!("disable policy pack {pack}")),
        },
        Cmd::Dr { cmd } => match cmd {
            crate::cli::DrCmd::Inspect { .. } => return None,
            crate::cli::DrCmd::Export { out, .. } => Some(format!(
                "export disaster recovery bundle to {}",
                out.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<default>".to_string())
            )),
            crate::cli::DrCmd::Import { file, .. } => Some(format!("import disaster recovery bundle from {}", file.display())),
        },
    }
}

/// The actual dispatch. Split out of [`dispatch`] so the `--dry-run`
/// gate can run first without duplicating the whole match.
#[allow(unused_variables)] // the destructured fields below are not used here; the real handler re-destructures from cmd.
async fn dispatch_inner(cli: &Cli, cmd: &Cmd, out: &Output) -> Dispatch {
    match cmd {
        Cmd::Version => {
            let protocol = sovereign_core::domain::PROTOCOL_VERSION;
            if matches!(out.format(), crate::output::Format::Text) {
                let _ = out.text(&format!(
                    "sovereign {} (protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    protocol
                ));
            } else {
                let env = Envelope::<VersionData>::ok(VersionData {
                    version: env!("CARGO_PKG_VERSION"),
                    protocol,
                    target_triple: env!("SOVEREIGN_TARGET_TRIPLE"),
                    features: VersionFeatures {
                        git: true,
                        build: true,
                        fleet: true,
                    },
                });
                let _ = out.success(&env);
            }
            Dispatch::Ok
        }
        Cmd::Init {
            framework,
            force,
            output,
            name,
            print_frameworks,
        } => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            commands_init::run(
                out,
                &cwd,
                *framework,
                *force,
                output,
                name.clone(),
                *print_frameworks,
                &crate::connect::default_db_path(),
            )
            .await
        }
        Cmd::App { cmd } => {
            return crate::commands_app::run(cmd, out).await;
        }
        Cmd::Preview { cmd } => {
            return crate::commands_preview::run(cmd, out).await;
        }
        Cmd::Dev { .. } => {
            return crate::commands_dev::run(cli, cmd, out).await;
        }
        Cmd::Explain { id, json } => {
            return crate::commands_explain::run(id, *json, out).await;
        }
        Cmd::Login {
            no_input,
            master_key,
            migrate,
        } => commands_login::run(out, *no_input, master_key.as_deref(), *migrate).await,
        Cmd::Deploy { .. } => {
            // F4: actually call the use case. Falls back to a stub on
            // --dry-run (the spec says subcommands should "print what
            // would be done and exit 0").
            return crate::commands_deploy::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Rollback { .. } => {
            return crate::commands_rollback::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Logs { .. } => {
            return crate::commands_logs::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Status { .. } => {
            return crate::commands_status::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Deployment { .. } => {
            return crate::commands_deployment::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Source { cmd } => {
            return crate::commands_source::run(cmd, out).await;
        }
        Cmd::Job { .. } => {
            return crate::commands_job::run(cmd, out).await; // --dry-run: forward to the real handler
        }
        Cmd::Domain { cmd } => {
            return crate::commands_domain::run(cmd, out).await;
        },
        Cmd::Secret { cmd } => match cmd {
            SecretCmd::Set { key, app } => {
                return crate::commands_secret::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            SecretCmd::List { .. } => {
                return crate::commands_secret::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            SecretCmd::Rotate { key, app } => {
                return crate::commands_secret::run(cmd, out).await; // --dry-run: forward to the real handler
            }
        },
        Cmd::Backup { cmd } => match cmd {
            BackupCmd::Create { app } => {
                return crate::commands_backup::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            BackupCmd::List => {
                return crate::commands_backup::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            BackupCmd::Verify { .. } => {
                return crate::commands_backup::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            BackupCmd::Restore { .. } => {
                return crate::commands_backup::run(cmd, out).await; // --dry-run: forward to the real handler
            }
            BackupCmd::Prune { .. } => {
                return crate::commands_backup::run(cmd, out).await; // --dry-run: forward to the real handler
            }
        },
        Cmd::Doctor {
            level,
            explain,
            fix,
            report,
            json,
        } => {
            return crate::commands_doctor::run(out, *level, *explain, *fix, report.clone(), *json)
                .await; // --dry-run: forward to the real handler
        }
        Cmd::Update { cmd } => match cmd {
            UpdateCmd::Check { channel, manifest } => {
                return crate::commands_update::run_check(
                    out,
                    channel.map(|c| c.to_update_channel()),
                    manifest.as_deref(),
                )
                .await; // --dry-run: forward to the real handler
            }
            UpdateCmd::Apply {
                channel,
                target,
                manifest,
                no_swap,
                wait,
                force,
            } => {
                return crate::commands_update::run_apply(
                    out,
                    channel.map(|c| c.to_update_channel()),
                    target.as_deref(),
                    manifest.as_deref(),
                    *no_swap,
                    *wait,
                    force.as_deref(),
                )
                .await; // --dry-run: forward to the real handler
            }
            UpdateCmd::Rollback { reason } => {
                return crate::commands_update::run_rollback(out, reason.as_deref()).await;
                // --dry-run: forward to the real handler
            }
            UpdateCmd::History { limit } => {
                return crate::commands_update::run_history(out, *limit).await; // --dry-run: forward to the real handler
            }
            UpdateCmd::Policy { cmd } => match cmd {
                crate::cli::PolicyCmd::Show => {
                    return crate::commands_update::run_policy_show(out).await;
                }
                crate::cli::PolicyCmd::Set {
                    channel,
                    apply_policy,
                    check_interval_secs,
                } => {
                    return crate::commands_update::run_policy_set(
                        out,
                        channel.map(|c| c.to_update_channel()),
                        apply_policy.map(|a| a.to_apply_policy()),
                        *check_interval_secs,
                        crate::commands_update::CLI_ACTOR,
                    )
                    .await;
                }
            },
            UpdateCmd::Pin { version } => {
                return crate::commands_update::run_pin(out, version, crate::commands_update::CLI_ACTOR).await;
            }
            UpdateCmd::Unpin => {
                return crate::commands_update::run_unpin(out, crate::commands_update::CLI_ACTOR).await;
            }
        },
        Cmd::Completions { shell } => {
            use clap::CommandFactory;
            let mut cmd = Cli::command();
            let bin = cmd.get_name().to_string();
            // Nushell is not yet in clap_complete's Shell enum; we emit a
            // shell script compatible with Nushell's `source` command
            // (same as Bash) until the upstream crate adds it.
            let shell = match shell {
                crate::cli::Shell::Bash => clap_complete::Shell::Bash,
                crate::cli::Shell::Zsh => clap_complete::Shell::Zsh,
                crate::cli::Shell::Fish => clap_complete::Shell::Fish,
                crate::cli::Shell::Nushell => clap_complete::Shell::Bash,
                crate::cli::Shell::Powershell => clap_complete::Shell::PowerShell,
            };
            clap_complete::generate(shell, &mut cmd, bin, &mut std::io::stdout());
            Dispatch::Ok
        }
        Cmd::Validate { path } => {
            // Forward to the dedicated `commands_validate` module.
            // The path is moved into validate_path which is owned
            // by `app_yaml`; we just pass the &Path here.
            crate::commands_validate::run(out, path).await
        }
        Cmd::Service { cmd } => {
            // Service install/remove/restart mutate the HOST (apt +
            // systemd units). The store is mandatory — same posture as
            // `user`/`token`: an operator mutation without an audit
            // trail is not allowed to run.
            let store = crate::commands_daemon::build_store().await;
            let store = match store {
                Some(s) => s,
                None => return Dispatch::Err(AppExit::Generic),
            };
            return crate::commands_service::run(cmd, out, store.as_ref(), cli.token.as_deref())
                .await;
        }
        Cmd::Daemon { .. } => {
            return crate::commands_daemon::run(cmd, out).await;
        }
        Cmd::Chatops { cmd } => {
            return crate::commands_chatops::run(cmd, out).await;
        }
        Cmd::User { cmd } => {
            let store = crate::commands_daemon::build_store().await;
            let store = match store {
                Some(s) => s,
                None => return Dispatch::Err(AppExit::Generic),
            };
            let token = cli.token.as_deref();
            if let Err(e) =
                crate::commands_user::dispatch(cmd.clone(), store.as_ref(), token, out).await
            {
                let _ = out.err(&e.to_string());
                return Dispatch::Err(AppExit::Generic);
            }
            Dispatch::Ok
        }
        Cmd::Token { cmd } => {
            let store = crate::commands_daemon::build_store().await;
            let store = match store {
                Some(s) => s,
                None => return Dispatch::Err(AppExit::Generic),
            };
            let token = cli.token.as_deref();
            if let Err(e) =
                crate::commands_token::dispatch(cmd.clone(), store.as_ref(), token, out).await
            {
                let _ = out.err(&e.to_string());
                return Dispatch::Err(AppExit::Generic);
            }
            Dispatch::Ok
        }
        Cmd::Notify { cmd } => {
            return crate::commands_notify::run(cmd, out).await;
        }
        Cmd::Server { cmd } => {
            return crate::commands_server::run(cmd, out).await;
        }
        Cmd::Phpmyadmin { cmd } => {
            return crate::commands_hosting::run_phpmyadmin(cmd, out).await;
        }
        Cmd::Ftp { cmd } => {
            return crate::commands_hosting::run_ftp(cmd, out).await;
        }
        Cmd::Cloud { cmd } => {
            return crate::commands_server::run_cloud(cmd, out).await;
        }
        Cmd::Ui { port, bind } => {
            return crate::commands_ui::run(*port, bind, &cli.url, cli.token.as_deref(), out).await;
        }
        Cmd::Tui { refresh_ms } => {
            return crate::commands_tui::run(&cli.url, *refresh_ms, cli.token.as_deref(), out)
                .await;
        }
        Cmd::Agent { cmd } => {
            return crate::commands_agent::run(cmd, out).await;
        }
        Cmd::Optimize { app, apply } => {
            return crate::commands_optimize::run(app, *apply, out).await;
        }
        Cmd::Bench { cmd } => {
            return crate::commands_bench::run(cmd, out).await;
        }
        Cmd::Db { cmd } => {
            return crate::commands_db::run(cmd, cli.dry_run, out).await;
        }
        Cmd::Audit { cmd } => {
            return crate::commands_audit::run(cmd, out).await;
        }
        Cmd::Man { dir } => {
            use clap::CommandFactory;
            use clap_mangen::Man;
            let cmd = Cli::command();
            let path = std::path::Path::new(dir).join(format!("{}.1", cmd.get_name()));
            let mut file = match std::fs::File::create(&path) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("sovereign: cannot create {}: {}", path.display(), e);
                    return Dispatch::Err(AppExit::Usage);
                }
            };
            let man = Man::new(cmd);
            if let Err(e) = man.render(&mut file) {
                eprintln!("sovereign: cannot render man page: {e}");
                return Dispatch::Err(AppExit::Generic);
            }
            let _ = out.ok(&format!("wrote {}", path.display()));
            Dispatch::Ok
        }
        Cmd::Build { cmd } => commands_build::run(cmd, out).await,
        Cmd::Exec { .. } => crate::commands_exec::run(cmd, out).await,
        Cmd::Mcp { .. } => crate::commands_mcp::run(cmd, out).await,
        Cmd::Dr { .. } => crate::commands_dr::run(cmd, out).await,
        Cmd::Ha { .. } => crate::commands_ha::run(cmd, out).await,
        Cmd::Policy { .. } => crate::commands_policy::run(cmd, out).await,
    }
}

// The V0 stub helper is removed; the --dry-run path forwards
// directly to the real handler. The real handler decides what dry-run
// means for its command.

// --- Data shapes for JSON envelopes -----------------------------------------

#[derive(Serialize)]
struct NoData {}

#[derive(Serialize)]
struct VersionFeatures {
    git: bool,
    build: bool,
    fleet: bool,
}

#[derive(Serialize)]
struct VersionData {
    version: &'static str,
    protocol: u32,
    target_triple: &'static str,
    features: VersionFeatures,
}

/// The JSON payload of a `--dry-run` response. `would` is a
/// human-readable description of the action that was *not* taken.
#[derive(Serialize)]
struct DryRunData {
    dry_run: bool,
    would: String,
    request: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::*;

    /// Every *mutating* command must be intercepted by the dry-run
    /// gate. Before the gate existed, `--dry-run` was parsed and then
    /// ignored, so `sovereign deploy --dry-run` performed a real
    /// deploy and `sovereign rollback api --dry-run` performed a real
    /// rollback. The list below is the regression net: a mutating
    /// command that is missing here would mutate the host under
    /// `--dry-run`.
    #[test]
    fn deploy_dry_run_exposes_canonical_local_request_without_secrets() {
        let cmd = Cmd::Deploy {
            app: Some("web".into()),
            image: Some("registry.example/web:v1".into()),
            strategy: Strategy::BlueGreen,
            wait: false,
            watch: true,
            no_lock: false,
            native_binary: None,
            native_exec_start: None,
            server: Some("edge-01".into()),
            policy_warn_allow: false,
        };
        let plan = dry_run_plan(&cmd).expect("deploy is mutating");
        let request = dry_run_request(&cmd, &plan);
        assert_eq!(request["schema_version"], 1);
        assert_eq!(request["transport"], "local");
        assert_eq!(request["operation"], "deployment.submit");
        assert_eq!(request["body"]["app"], "web");
        assert_eq!(request["body"]["server"], "edge-01");
        assert!(request.get("token").is_none());
        assert!(request.get("password").is_none());
    }

    #[test]
    fn preview_dry_run_requests_are_versioned_and_operation_specific() {
        let cases = [
            (Cmd::Preview { cmd: crate::cli::PreviewCmd::Enable { app: "web".into(), domain_suffix: "preview.example.test".into(), max_live: 3, ttl_hours: 72, with_secrets: false } }, "preview.policy.enable"),
            (Cmd::Preview { cmd: crate::cli::PreviewCmd::Disable { app: "web".into(), destroy_now: true } }, "preview.policy.disable"),
            (Cmd::Preview { cmd: crate::cli::PreviewCmd::Create { app: "web".into(), branch: Some("feature".into()), commit: Some("abc1234".into()), hostname: None, with_secrets: false, ttl_hours: Some(24) } }, "preview.create"),
            (Cmd::Preview { cmd: crate::cli::PreviewCmd::Destroy { target: "feature".into(), app: Some("web".into()) } }, "preview.destroy"),
        ];
        for (cmd, expected_operation) in cases {
            let plan = dry_run_plan(&cmd).expect("preview mutation is intercepted");
            let request = dry_run_request(&cmd, &plan);
            assert_eq!(request["schema_version"], 1);
            assert_eq!(request["transport"], "local");
            assert_eq!(request["operation"], expected_operation);
            assert!(request["body"].is_object());
        }
    }

    #[test]
    fn dry_run_intercepts_every_mutating_command() {
        use crate::cli::BackupCmd as B;
        use crate::cli::DaemonCmd as D;
        use crate::cli::DomainCmd as Dom;
        use crate::cli::NotifyChannelCmd as NC;
        use crate::cli::NotifyCmd as N;
        use crate::cli::SecretCmd as S;
        use crate::cli::ServiceCmd as Sv;
        use crate::cli::TokenCmd as T;
        use crate::cli::UpdateCmd as U;
        use crate::cli::UserCmd as Us;

        let mutating: Vec<Cmd> = vec![
            Cmd::Deploy {
                app: Some("a".into()),
                image: Some("img".into()),
                strategy: Strategy::BlueGreen,
                wait: false,
                watch: false,
                no_lock: false,
                native_binary: None,
                native_exec_start: None,
                server: None,
                policy_warn_allow: false,
            },
            Cmd::Rollback {
                app: "a".into(),
                to: None,
                list: false,
                limit: 20,
                reason: None,
                wait: false,
            },
            Cmd::Optimize {
                app: "a".into(),
                apply: true,
            },
            Cmd::Secret {
                cmd: S::Set {
                    key: "K".into(),
                    app: "a".into(),
                },
            },
            Cmd::Secret {
                cmd: S::Rotate {
                    key: "K".into(),
                    app: "a".into(),
                },
            },
            Cmd::Backup {
                cmd: B::Create { app: Some("a".into()) },
            },
            Cmd::Backup {
                cmd: B::Restore {
                    backup_id: "id".into(),
                    to: Some("/tmp/x".into()),
                    as_job: false,
                    force: false,
                    reason: None,
                },
            },
            Cmd::Backup {
                cmd: B::Prune {
                    keep_last: Some(7),
                    older_than: None,
                    scope: None,
                    dry_run: false,
                },
            },
            Cmd::Domain {
                cmd: Dom::Add {
                    hostname: "h.example.com".into(),
                    app: "a".into(),
                    timeout_secs: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                },
            },
            Cmd::Service {
                cmd: Sv::Install {
                    kind: "nginx".into(),
                    version: None,
                    no_start: false,
                },
            },
            Cmd::Service {
                cmd: Sv::Remove {
                    kind: "nginx".into(),
                    purge: false,
                },
            },
            Cmd::Service {
                cmd: Sv::Restart {
                    kind: "nginx".into(),
                },
            },
            Cmd::User {
                cmd: Us::Add {
                    email: "a@b.c".into(),
                    password: false,
                    oidc: None,
                    role: "viewer".into(),
                    name: None,
                },
            },
            Cmd::User {
                cmd: Us::Disable {
                    email: "a@b.c".into(),
                },
            },
            Cmd::User {
                cmd: Us::Enable {
                    email: "a@b.c".into(),
                },
            },
            Cmd::User {
                cmd: Us::SetPassword {
                    email: "a@b.c".into(),
                },
            },
            Cmd::Token {
                cmd: T::Create {
                    name: "n".into(),
                    scopes: "app.deploy".into(),
                    ttl: None,
                },
            },
            Cmd::Token {
                cmd: T::Revoke { name: "n".into() },
            },
            Cmd::Notify {
                cmd: N::Channel {
                    cmd: NC::Add {
                        label: "l".into(),
                        kind: ChannelKindArg::Slack,
                        config: "{}".into(),
                        disabled: false,
                    },
                },
            },
            Cmd::App {
                cmd: AppCmd::Config {
                    cmd: crate::cli::AppConfigCmd::Show { app: "a".into() },
                },
            },
            Cmd::App {
                cmd: AppCmd::Config {
                    cmd: crate::cli::AppConfigCmd::Set {
                        app: "a".into(),
                        cpu: Some("1.5".into()),
                        memory: Some("512MiB".into()),
                        pids: Some(100),
                        network: Some("isolated".into()),
                        egress_allow: vec![],
                        ports: Some("none".into()),
                        port_allowlist: vec![],
                        userns: Some("host".into()),
                        read_only_root: Some(false),
                    },
                },
            },
            Cmd::Notify {
                cmd: N::Channel {
                    cmd: NC::Remove { id: "id".into() },
                },
            },
            Cmd::Update {
                cmd: U::Apply {
                    channel: Some(UpdateChannelArg::Stable),
                    target: None,
                    manifest: None,
                    no_swap: false,
                    wait: false,
                    force: None,
                },
            },
            Cmd::Update {
                cmd: U::Policy {
                    cmd: crate::cli::PolicyCmd::Set {
                        channel: None,
                        apply_policy: None,
                        check_interval_secs: None,
                    },
                },
            },
            Cmd::Update {
                cmd: U::Pin {
                    version: "0.5.0".into(),
                },
            },
            Cmd::Update {
                cmd: U::Unpin,
            },
            Cmd::Update {
                cmd: U::Rollback { reason: None },
            },
            Cmd::Chatops {
                cmd: ChatopsCmd::Init {
                    user: "a@b.c".into(),
                },
            },
            Cmd::Chatops {
                cmd: ChatopsCmd::Revoke {
                    user: "a@b.c".into(),
                },
            },
            Cmd::Daemon {
                cmd: D::Install {
                    unit_name: "sovereign-daemon".into(),
                },
            },
            Cmd::App {
                cmd: AppCmd::Create {
                    name: Some("a".into()),
                    env: "dev".into(),
                    owner: "system".into(),
                },
            },
            Cmd::App {
                cmd: AppCmd::Set {
                    name: "a".into(),
                    args: SetArgs {
                        auto_deploy: Some(true),
                        source_branch: None,
                        deploy_mode: None,
                        image_ref: None,
                        source_repo: None,
                        auto_deploy_window: None,
                        max_auto_deploys_per_hour: None,
                        unset: vec![],
                    },
                },
            },
            Cmd::App {
                cmd: AppCmd::Config {
                    cmd: crate::cli::AppConfigCmd::Show { app: "a".into() },
                },
            },
            Cmd::App {
                cmd: AppCmd::Config {
                    cmd: crate::cli::AppConfigCmd::Set {
                        app: "a".into(),
                        cpu: Some("1.5".into()),
                        memory: Some("512MiB".into()),
                        pids: Some(100),
                        network: Some("isolated".into()),
                        egress_allow: vec![],
                        ports: Some("none".into()),
                        port_allowlist: vec![],
                        userns: Some("host".into()),
                        read_only_root: Some(false),
                    },
                },
            },
            Cmd::Phpmyadmin {
                cmd: crate::cli::PhpmyadminCmd::Link {
                    app: "shop".into(),
                    user: "alice@example.com".into(),
                    hostname: Some("pma.example.com".into()),
                    database: None,
                },
            },
            Cmd::Phpmyadmin {
                cmd: crate::cli::PhpmyadminCmd::Unlink {
                    app: "shop".into(),
                    user: "alice@example.com".into(),
                },
            },
            Cmd::Ftp {
                cmd: crate::cli::FtpCmd::Grant {
                    app: "shop".into(),
                    user: "alice@example.com".into(),
                    ttl_hours: 24,
                },
            },
            Cmd::Ftp {
                cmd: crate::cli::FtpCmd::Revoke {
                    app: "shop".into(),
                    user: "alice@example.com".into(),
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Issue {
                        domain: "pma.example.com".into(),
                        service: "phpmyadmin".into(),
                        alt_domains: vec![],
                        staging: false,
                        dns_provider: None,
                        email: None,
                        binary: None,
                    },
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Renew {
                        domain: None,
                        all: true,
                        dry_run: false,
                    },
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Dns(crate::cli::DnsCmd::Set {
                        provider: "cloudflare".into(),
                        token: "t".into(),
                    }),
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::UninstallTimer,
                },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Cancel { id: "id".into() },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Approve { id: "id".into() },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Resume { id: "id".into() },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Close { id: "id".into() },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Auth {
                    cmd: crate::cli::CloudAuthCmd::Set {
                        provider: "hetzner".into(),
                        account: "".into(),
                        token_file: None,
                        token: None,
                    },
                },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Auth {
                    cmd: crate::cli::CloudAuthCmd::Clear {
                        provider: "hetzner".into(),
                        account: "".into(),
                    },
                },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Create {
                    provider: "hetzner".into(),
                    region: "fsn1".into(),
                    size: "cx22".into(),
                    label: "web1".into(),
                },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Destroy {
                    provider: "hetzner".into(),
                    vm_id: "123".into(),
                },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Add {
                    spec: "bare:root@host".into(),
                    wait: false,
                },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Remove {
                    hostname: "host".into(),
                    destroy: true,
                },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Inspect {
                    hostname: "host".into(),
                    app_id: uuid::Uuid::nil(),
                    deployment_id: uuid::Uuid::nil(),
                },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Logs {
                    hostname: "host".into(),
                    app_id: uuid::Uuid::nil(),
                    deployment_id: uuid::Uuid::nil(),
                    lines: 50,
                },
            },
            Cmd::Preview {
                cmd: crate::cli::PreviewCmd::Enable {
                    app: "web".into(),
                    domain_suffix: "preview.test".into(),
                    max_live: 3,
                    ttl_hours: 72,
                    with_secrets: false,
                },
            },
            Cmd::Preview {
                cmd: crate::cli::PreviewCmd::Disable { app: "web".into(), destroy_now: true },
            },
            Cmd::Preview {
                cmd: crate::cli::PreviewCmd::Create {
                    app: "web".into(), branch: Some("feat".into()), commit: Some("abc1234".into()),
                    hostname: None, with_secrets: false, ttl_hours: Some(48),
                },
            },
            Cmd::Preview {
                cmd: crate::cli::PreviewCmd::Destroy {
                    target: "feat".into(),
                    app: Some("web".into()),
                },
            },
        ];

        for cmd in &mutating {
            let plan = dry_run_plan(cmd);
            assert!(
                plan.is_some(),
                "a mutating command must be intercepted by --dry-run: {cmd:?}"
            );
            let plan = plan.expect("checked above");
            assert!(
                !plan.is_empty(),
                "the dry-run plan must say what would happen: {cmd:?}"
            );
        }
    }

    /// Read-only commands must NOT be intercepted: there is nothing
    /// to preview, and running them is safe. Blocking them would make
    /// `sovereign --dry-run status` useless.
    #[test]
    fn dry_run_lets_read_only_commands_run() {
        use crate::cli::BackupCmd as B;
        use crate::cli::DaemonCmd as D;
        use crate::cli::DomainCmd as Dom;
        use crate::cli::NotifyChannelCmd as NC;
        use crate::cli::NotifyCmd as N;
        use crate::cli::SecretCmd as S;
        use crate::cli::ServiceCmd as Sv;
        use crate::cli::TokenCmd as T;
        use crate::cli::UpdateCmd as U;
        use crate::cli::UserCmd as Us;

        let read_only: Vec<Cmd> = vec![
            Cmd::Version,
            Cmd::Logs {
                app: "a".into(),
                tail: 10,
                follow: false,
                since: None,
                grep: None,
                json: false,
                timestamps: true,
                no_timestamps: false,
            },
            Cmd::Status { app: None },
            Cmd::Validate {
                path: std::path::PathBuf::from("app.yaml"),
            },
            Cmd::Completions { shell: Shell::Bash },
            Cmd::Secret {
                cmd: S::List { app: "a".into() },
            },
            Cmd::Backup { cmd: B::List },
            Cmd::Backup {
                cmd: B::Verify {
                    backup_id: "id".into(),
                },
            },
            Cmd::Domain {
                cmd: Dom::List { app: "a".into() },
            },
            Cmd::Service { cmd: Sv::List },
            Cmd::Service {
                cmd: Sv::Status {
                    kind: "nginx".into(),
                },
            },
            Cmd::Service {
                cmd: Sv::Validate {
                    kind: "nginx".into(),
                },
            },
            Cmd::User {
                cmd: Us::List { role: None },
            },
            Cmd::User { cmd: Us::Whoami },
            Cmd::Token { cmd: T::List },
            Cmd::Notify {
                cmd: N::Channel { cmd: NC::List },
            },
            Cmd::Update {
                cmd: U::Check {
                    channel: None,
                    manifest: None,
                },
            },
            Cmd::Update {
                cmd: U::History { limit: 10 },
            },
            Cmd::Chatops {
                cmd: ChatopsCmd::Bindings,
            },
            Cmd::Daemon { cmd: D::Status },
            Cmd::Phpmyadmin {
                cmd: crate::cli::PhpmyadminCmd::Status,
            },
            Cmd::Ftp {
                cmd: crate::cli::FtpCmd::List,
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Dns(crate::cli::DnsCmd::List),
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Timer,
                },
            },
            Cmd::Service {
                cmd: Sv::Le {
                    cmd: crate::cli::LeCmd::Certs,
                },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::List {
                    state: None,
                    kind: None,
                    limit: 20,
                },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Status {
                    id: "id".into(),
                    verbose: false,
                },
            },
            Cmd::Job {
                cmd: crate::cli::JobCmd::Wait {
                    id: "id".into(),
                    timeout: 1,
                },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Auth {
                    cmd: crate::cli::CloudAuthCmd::Show {
                        provider: "hetzner".into(),
                        account: "".into(),
                    },
                },
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Providers,
            },
            Cmd::Cloud {
                cmd: crate::cli::CloudCmd::Ls {
                    provider: "hetzner".into(),
                },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::List,
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Status { hostname: "host".into() },
            },
            Cmd::Server {
                cmd: crate::cli::ServerCmd::Versions,
            },
            Cmd::App {
                cmd: crate::cli::AppCmd::List { all: false },
            },
            Cmd::Preview {
                cmd: crate::cli::PreviewCmd::List {
                    app: None,
                    json: false,
                },
            },
            Cmd::Dev {
                port: None,
                no_secrets: false,
                no_build: false,
                no_watch: false,
                cmd: None,
                args: vec![],
            },
            Cmd::Explain {
                id: "test-id".into(),
                json: false,
            },
        ];

        for cmd in &read_only {
            assert!(
                dry_run_plan(cmd).is_none(),
                "a read-only command must still run under --dry-run: {cmd:?}"
            );
        }
    }

    #[test]
    fn server_inspect_cli_parses_host_and_uuid_arguments() {
        use clap::Parser;
        let app_id = uuid::Uuid::new_v4();
        let deployment_id = uuid::Uuid::new_v4();
        let app_id_arg = app_id.to_string();
        let deployment_id_arg = deployment_id.to_string();
        let cli = Cli::try_parse_from([
            "sovereign",
            "server",
            "inspect",
            "worker-01",
            "--app-id",
            app_id_arg.as_str(),
            "--deployment-id",
            deployment_id_arg.as_str(),
        ]).expect("server inspect CLI should parse");
        match cli.cmd {
            Some(Cmd::Server { cmd: ServerCmd::Inspect { hostname, app_id: parsed_app, deployment_id: parsed_deployment } }) => {
                assert_eq!(hostname, "worker-01");
                assert_eq!(parsed_app, app_id);
                assert_eq!(parsed_deployment, deployment_id);
            }
            other => panic!("unexpected command parsed: {other:?}"),
        }
    }

    #[tokio::test]
    async fn version_reports_protocol_and_features() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["sovereign", "version"]).expect("parse version");
        let out = crate::output::Output::new(crate::output::Format::Json, true);
        let res = dispatch(&cli, &out).await;
        assert!(matches!(res, Dispatch::Ok));

        let out_txt = crate::output::Output::new(crate::output::Format::Text, true);
        let res_txt = dispatch(&cli, &out_txt).await;
        assert!(matches!(res_txt, Dispatch::Ok));
    }
}
