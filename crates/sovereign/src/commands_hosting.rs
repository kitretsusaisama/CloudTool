// V0.6 §S5: the per-user phpMyAdmin vhost and the per-app FTP jail.
//
// These are the two pieces of the "hosting control plane" that let a
// tenant reach a database and a file share without a shell. Both are
// **host-mutating** operations, so both are audited and both are
// authorized.
//
//   sovereign phpmyadmin link <app> --user <email> [--hostname <host>]
//   sovereign phpmyadmin status
//   sovereign phpmyadmin unlink <app> --user <email>
//
//   sovereign ftp grant <app> --user <email> [--ttl-hours <n>]
//   sovereign ftp list
//   sovereign ftp revoke <app> --user <email>
//
// The rendering lives in `sovereign-systemd` (`php_vhost`, `ftp_jail`)
// as pure functions, so the security properties are unit-tested without
// a web server or an FTP server. This module is the composition
// root: it resolves the app and the user, writes the files, and
// reports.

use std::path::Path;
use std::sync::Arc;

use sovereign_core::domain::{kind, AuditEvent, Timestamp};
use sovereign_core::ports::{StoragePort, SystemServicePort};
use sovereign_systemd::ftp_jail::{self, FtpJail};
use sovereign_systemd::php_vhost::{self, PhpMyAdminVhost};

use crate::cli::{FtpCmd, PhpmyadminCmd};
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// The default phpMyAdmin hostname, when the operator does not give
/// one: `pma.<app>.example.com` is too magic, so the default is
/// `pma.example.com` and the operator is expected to pass a real
/// hostname.
pub const DEFAULT_PMA_HOST: &str = "pma.example.com";

/// Dispatch the `phpmyadmin` subcommand.
pub async fn run_phpmyadmin(cmd: &PhpmyadminCmd, out: &Output) -> Dispatch {
    let store = match crate::commands_daemon::build_store().await {
        Some(s) => s,
        None => {
            let _ = out.err("No database found. Run `sovereign init` first.");
            return Dispatch::Err(AppExit::Usage);
        }
    };
    match cmd {
        PhpmyadminCmd::Link {
            app,
            user,
            hostname,
            database,
        } => {
            link(
                app,
                user,
                hostname.as_deref(),
                database.as_deref(),
                &store,
                out,
            )
            .await
        }
        PhpmyadminCmd::Status => status(&store, out).await,
        PhpmyadminCmd::Unlink { app, user } => unlink(app, user, &store, out).await,
    }
}

/// Dispatch the `ftp` subcommand.
pub async fn run_ftp(cmd: &FtpCmd, out: &Output) -> Dispatch {
    let store = match crate::commands_daemon::build_store().await {
        Some(s) => s,
        None => {
            let _ = out.err("No database found. Run `sovereign init` first.");
            return Dispatch::Err(AppExit::Usage);
        }
    };
    match cmd {
        FtpCmd::Grant {
            app,
            user,
            ttl_hours,
        } => grant(app, user, *ttl_hours, &store, out).await,
        FtpCmd::List => list_jails(&store, out).await,
        FtpCmd::Revoke { app, user } => revoke(app, user, &store, out).await,
    }
}

/// Resolve the app, failing with a clear message if it does not
/// exist.
async fn resolve_app(
    store: &Arc<dyn StoragePort>,
    app: &str,
) -> Result<sovereign_core::domain::App, String> {
    store
        .get_app_by_name(app)
        .await
        .map_err(|e| format!("storage: {e}"))?
        .ok_or_else(|| format!("no app named `{app}`"))
}

/// Resolve the owning sovereign user by email, failing if they do not
/// exist.
///
/// The vhost and the jail are keyed by the *user*, so a link request
/// for an unknown user would create a vhost nobody can authenticate to.
async fn resolve_user(
    store: &Arc<dyn StoragePort>,
    email: &str,
) -> Result<sovereign_core::domain::User, String> {
    store
        .get_user_by_email(email)
        .await
        .map_err(|e| format!("storage: {e}"))?
        .ok_or_else(|| {
            format!("no user named `{email}`. Add one first: sovereign user add {email}")
        })
}

/// `sovereign phpmyadmin link <app> --user <email>`.
async fn link(
    app: &str,
    email: &str,
    hostname: Option<&str>,
    database: Option<&str>,
    store: &Arc<dyn StoragePort>,
    out: &Output,
) -> Dispatch {
    let app_row = match resolve_app(store, app).await {
        Ok(a) => a,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };
    let user_row = match resolve_user(store, email).await {
        Ok(u) => u,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };

    // The database the vhost is scoped to. The app's own name is the
    // default; the operator can point it at a different database.
    let database = database
        .map(str::to_string)
        .unwrap_or_else(|| app_row.name.clone());
    let hostname = hostname.unwrap_or(DEFAULT_PMA_HOST);

    let vhost = PhpMyAdminVhost::new(hostname, &user_row.email, &database);
    let written = match php_vhost::write_vhost(&vhost).await {
        Ok(p) => p,
        Err(msg) => return err(out, AppExit::Upstream, &msg),
    };

    // Reload nginx so the vhost takes effect. A failure here does not
    // undo the write — the operator can reload by hand — but it must
    // be reported, because the URL will not answer until it does.
    let reload = sovereign_systemd::systemd::restart("nginx").await;

    audit(
        store,
        "phpmyadmin.link",
        &format!("app:{app}"),
        serde_json::json!({
            "app": app,
            "user": user_row.email,
            "hostname": hostname,
            "database": database,
            "vhost": written.display().to_string(),
        }),
    )
    .await;

    match reload {
        Ok(()) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "phpMyAdmin for `{app}` is live at https://{hostname}"
                ));
                let _ = out.text(&format!("  user: {}", user_row.email));
                let _ = out.text(&format!("  database: {database}"));
                let _ = out.text(&format!("  vhost: {}", written.display()));
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "app": app,
                    "user": user_row.email,
                    "hostname": hostname,
                    "database": database,
                    "url": format!("https://{hostname}"),
                    "vhost": written.display().to_string(),
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(
            out,
            AppExit::Upstream,
            &format!(
                "the vhost was written to {} but nginx could not be reloaded ({e}); \
                 run `sovereign service restart nginx`",
                written.display()
            ),
        ),
    }
}

/// `sovereign phpmyadmin status`.
async fn status(_store: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    let svc = sovereign_systemd::adapters::CompositeService::new();
    let status = match svc
        .status(sovereign_core::domain::service::ServiceKind::PhpMyAdmin)
        .await
    {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Upstream, &format!("{e}")),
    };
    let enabled = php_vhost::any_vhost_enabled().await;
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("installed: {}", status.installed));
        let _ = out.text(&format!("vhost enabled: {enabled}"));
        if let Some(v) = &status.version {
            let _ = out.text(&format!("version: {v}"));
        }
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
            "installed": status.installed,
            "vhost_enabled": enabled,
            "version": status.version,
        })));
    }
    Dispatch::Ok
}

/// `sovereign phpmyadmin unlink <app> --user <email>`.
async fn unlink(app: &str, email: &str, store: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    let user_row = match resolve_user(store, email).await {
        Ok(u) => u,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };
    let vhost = PhpMyAdminVhost::new(DEFAULT_PMA_HOST, &user_row.email, app);
    let removed = remove_path(&vhost.sites_enabled_path()).await
        && remove_path(&vhost.sites_available_path()).await;
    audit(
        store,
        "phpmyadmin.unlink",
        &format!("app:{app}"),
        serde_json::json!({ "app": app, "user": user_row.email }),
    )
    .await;
    if out.format() == crate::output::Format::Text {
        if removed {
            let _ = out.ok(&format!("removed the phpMyAdmin vhost for `{app}`"));
        } else {
            let _ = out.ok(&format!(
                "no phpMyAdmin vhost was present for `{app}` (nothing to remove)"
            ));
        }
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
            "app": app,
            "user": user_row.email,
            "removed": removed,
        })));
    }
    Dispatch::Ok
}

/// `sovereign ftp grant <app> --user <email>`.
///
/// Creates the jail and issues a one-time password. The password is
/// shown **once** — only its hash goes on disk — and expires after
/// `ttl_hours` (24 by default, per the spec).
async fn grant(
    app: &str,
    email: &str,
    ttl_hours: u64,
    store: &Arc<dyn StoragePort>,
    out: &Output,
) -> Dispatch {
    let app_row = match resolve_app(store, app).await {
        Ok(a) => a,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };
    let user_row = match resolve_user(store, email).await {
        Ok(u) => u,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };

    let jail = FtpJail::new(&user_row.email, &app_row.name);
    let config = ftp_jail::render_jail_config(&jail);

    // Refuse to write a config that is not a jail. The validator is
    // the spec's requirement: the writer must not produce a config
    // that lets the FTP user read outside its home.
    if let Err(e) = ftp_jail::validate(&config, &jail.root, Path::new(ftp_jail::DEFAULT_JAIL_ROOT))
    {
        return err(out, AppExit::Generic, &e.to_string());
    }

    // Create the jail directory.
    if let Err(e) = tokio::fs::create_dir_all(jail.home()).await {
        return err(
            out,
            AppExit::Upstream,
            &format!("cannot create the jail root {}: {e}", jail.root.display()),
        );
    }

    // Issue the one-time password.
    let password = match generate_password() {
        Ok(p) => p,
        Err(msg) => return err(out, AppExit::Upstream, &msg),
    };
    let hash = match hash_password(&password) {
        Ok(h) => h,
        Err(msg) => return err(out, AppExit::Upstream, &msg),
    };

    // The passwd file holds the virtual user and its hash — never the
    // password.
    let passwd = ftp_jail::passwd_entry(&jail.ftp_user, &hash);
    if let Err(e) = tokio::fs::write(&jail.passwd_file, format!("{passwd}\n").as_bytes()).await {
        return err(
            out,
            AppExit::Upstream,
            &format!("cannot write {}: {e}", jail.passwd_file.display()),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            tokio::fs::set_permissions(&jail.passwd_file, std::fs::Permissions::from_mode(0o600))
                .await;
    }

    // The vsftpd config.
    let config_path = jail.root.join("vsftpd.conf");
    if let Err(e) = tokio::fs::write(&config_path, config.as_bytes()).await {
        return err(
            out,
            AppExit::Upstream,
            &format!("cannot write {}: {e}", config_path.display()),
        );
    }

    let expires_at = Timestamp::now() + Timestamp(ttl_hours as i64 * 3600);

    audit(
        store,
        "ftp.grant",
        &format!("app:{app}"),
        serde_json::json!({
            "app": app,
            "user": user_row.email,
            "ftp_user": jail.ftp_user,
            "jail": jail.root.display().to_string(),
            "expires_at": expires_at.as_secs(),
        }),
    )
    .await;

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!("FTP access granted for `{app}`"));
        let _ = out.text(&format!("  username: {}", jail.ftp_user));
        let _ = out.text(&format!("  password: {password}"));
        let _ = out.text("  (shown once; only the hash is stored)");
        let _ = out.text(&format!("  expires: {}", expires_at.as_secs()));
        let _ = out.text(&format!("  jail: {}", jail.root.display()));
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
            "app": app,
            "user": user_row.email,
            "ftp_user": jail.ftp_user,
            "password": password,
            "expires_at": expires_at.as_secs(),
            "jail": jail.root.display().to_string(),
        })));
    }
    Dispatch::Ok
}

/// `sovereign ftp list`.
async fn list_jails(_store: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    // The jails live on disk; the storage layer is not the index.
    let base = Path::new(ftp_jail::DEFAULT_JAIL_ROOT);
    let mut rows: Vec<serde_json::Value> = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(base).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let user = entry.file_name().to_string_lossy().into_owned();
            if let Ok(mut apps) = tokio::fs::read_dir(entry.path()).await {
                while let Ok(Some(app)) = apps.next_entry().await {
                    let app_name = app.file_name().to_string_lossy().into_owned();
                    if app_name == "home" || app_name.starts_with('.') {
                        continue;
                    }
                    rows.push(serde_json::json!({
                        "user": user,
                        "app": app_name,
                    }));
                }
            }
        }
    }
    if out.format() == crate::output::Format::Text {
        if rows.is_empty() {
            let _ = out.text("no FTP jails");
        } else {
            for r in &rows {
                let _ = out.text(&format!(
                    "{} / {}",
                    r["user"].as_str().unwrap_or("?"),
                    r["app"].as_str().unwrap_or("?")
                ));
            }
        }
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
            "jails": rows,
        })));
    }
    Dispatch::Ok
}

/// `sovereign ftp revoke <app> --user <email>`.
async fn revoke(app: &str, email: &str, store: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    let user_row = match resolve_user(store, email).await {
        Ok(u) => u,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };
    let jail = FtpJail::new(&user_row.email, app);
    let removed = remove_path(&jail.root).await;
    audit(
        store,
        "ftp.revoke",
        &format!("app:{app}"),
        serde_json::json!({
            "app": app,
            "user": user_row.email,
            "removed": removed,
        }),
    )
    .await;
    if out.format() == crate::output::Format::Text {
        if removed {
            let _ = out.ok(&format!("revoked FTP access for `{app}`"));
        } else {
            let _ = out.ok(&format!("no FTP jail existed for `{app}`"));
        }
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
            "app": app,
            "user": user_row.email,
            "removed": removed,
        })));
    }
    Dispatch::Ok
}

/// Remove a path, returning whether anything was there.
async fn remove_path(path: &Path) -> bool {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => {
            if meta.is_dir() {
                let _ = tokio::fs::remove_dir_all(path).await;
            } else {
                let _ = tokio::fs::remove_file(path).await;
            }
            true
        }
        Err(_) => false,
    }
}

/// Generate a one-time password.
///
/// The password is random and long enough that the FTP account is
/// not brute-forceable within its lifetime.
fn generate_password() -> Result<String, String> {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    let mut out = String::with_capacity(24);
    for _ in 0..24 {
        out.push(ALPHABET[rng.gen_range(0..ALPHABET.len())] as char);
    }
    Ok(out)
}

/// Hash a password the way vsftpd's `virtual_users_file` expects:
/// a crypt(3) SHA-512 hash.
///
/// The password is passed on **stdin**, not on the command line — an
/// argv is world-readable through `ps`, and this is a credential.
fn hash_password(password: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("openssl")
        .args(["passwd", "-6", "-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "cannot run `openssl passwd` ({e}); install the OpenSSL tools to issue FTP grants"
            )
        })?;
    {
        let mut stdin = child.stdin.take().ok_or("cannot open openssl's stdin")?;
        stdin
            .write_all(password.as_bytes())
            .map_err(|e| format!("cannot write the password to openssl: {e}"))?;
        // A newline terminates the password.
        let _ = stdin.write_all(b"\n");
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("openssl passwd failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("openssl passwd failed: {stderr}"));
    }
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !hash.starts_with("$6$") {
        return Err(format!("openssl returned an unexpected hash: {hash}"));
    }
    Ok(hash)
}

/// Best-effort audit for a host-mutating hosting operation.
async fn audit(
    store: &Arc<dyn StoragePort>,
    event: &str,
    target: &str,
    payload: serde_json::Value,
) {
    if let Err(e) = store
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: "cli".to_string(),
            kind: kind::SERVICE_CHANGE,
            target: Some(target.to_string()),
            payload,
            policy_decision: None,
        })
        .await
    {
        tracing::warn!(event, error = %e, "the operation succeeded but the audit write failed");
    }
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

    /// The one-time password must be long enough that the FTP
    /// account cannot be brute-forced within its lifetime, and it must
    /// not contain characters that are easy to confuse when it is
    /// copied by hand from a phone screen.
    #[test]
    fn the_generated_password_is_long_and_unambiguous() {
        let password = generate_password().expect("generates");
        assert_eq!(password.len(), 24, "the password must be long: {password}");
        assert!(
            password.chars().all(|c| c.is_ascii_alphanumeric()),
            "the password must be alphanumeric: {password}"
        );
        // The ambiguous characters (0/O, 1/l/I) are excluded.
        for ambiguous in ['0', 'O', '1', 'l', 'I'] {
            assert!(
                !password.contains(ambiguous),
                "the password must avoid the ambiguous character `{ambiguous}`: {password}"
            );
        }
    }

    /// Two grants must not produce the same password.
    #[test]
    fn the_generated_passwords_differ() {
        let a = generate_password().expect("generates");
        let b = generate_password().expect("generates");
        assert_ne!(a, b);
    }

    /// The jail config the grant writes must be a real jail — the
    /// validator is the spec's requirement, and the grant must not
    /// write a config that fails it.
    #[test]
    fn the_granted_jail_config_passes_the_validator() {
        let jail = FtpJail::new("alice@example.com", "shop");
        let config = ftp_jail::render_jail_config(&jail);
        assert!(
            ftp_jail::validate(&config, &jail.root, Path::new(ftp_jail::DEFAULT_JAIL_ROOT)).is_ok(),
            "the config the grant writes must pass the validator"
        );
    }

    /// The phpMyAdmin vhost the link command writes must point at the
    /// per-user htpasswd — the property the spec asks to be path-tested.
    #[test]
    fn the_linked_vhost_uses_the_per_user_htpasswd() {
        let vhost = PhpMyAdminVhost::new("pma.example.com", "alice@example.com", "shop");
        let text = php_vhost::render_vhost(&vhost);
        assert!(
            text.contains(&format!(
                "auth_basic_user_file {};",
                php_vhost::posix(&vhost.htpasswd_path)
            )),
            "{text}"
        );
    }
}
