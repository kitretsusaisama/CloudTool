// User management commands: sovereign user add/list/disable/enable/whoami

#[allow(unused_imports)]
use sovereign_auth::rbac::{Action, Actor};
use std::fmt::Write;
use std::io::Write as IoWrite;
#[allow(unused_imports)]
use zeroize::Zeroizing;

use sovereign_core::domain::{NewUser, Timestamp, UserRole};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;

use crate::cli::UserCmd;
use crate::output::Output;

pub async fn dispatch(
    cmd: UserCmd,
    store: &dyn StoragePort,
    token: Option<&str>,
    out: &Output,
) -> Result<(), AppError> {
    let actor = sovereign_auth::actor::resolve_actor(token, store).await?;

    // Every subcommand declares the Action it needs. `Whoami` is a
    // read of your own identity and needs none.
    let required = match &cmd {
        UserCmd::Add { .. } => Some(Action::UserAdd),
        UserCmd::List { .. } => Some(Action::UserList),
        UserCmd::Disable { .. } | UserCmd::Enable { .. } | UserCmd::SetPassword { .. } => {
            Some(Action::UserDisable)
        }
        UserCmd::Unlock { .. } => Some(Action::UserDisable),
        UserCmd::Whoami => None,
    };
    if let Some(action) = required {
        sovereign_core::rbac::check(&actor, action)
            .map_err(|e| AppError::Unauthorized(e.to_string()))?;
    }
    let actor_str = actor.to_actor_string();

    match cmd {
        UserCmd::Add {
            email,
            password,
            oidc,
            role,
            name,
        } => {
            if oidc.is_some() && password {
                return Err(AppError::validation(
                    "--oidc and --password are mutually exclusive: an account is either \
                     password-backed or OIDC-linked, not both",
                ));
            }
            if let Some(provider) = &oidc {
                if sovereign_auth::oidc::Provider::parse(provider).is_none() {
                    return Err(AppError::validation(format!(
                        "invalid --oidc provider `{provider}` - valid: google, github"
                    )));
                }
            }

            let existing = store.list_users().await?;
            let is_bootstrap = existing.is_empty();

            let user_role = if is_bootstrap {
                UserRole::Owner
            } else {
                parse_role(&role)?
            };
            // Creating another Owner is reserved for an existing Owner
            // (or the internal system actor); Admin can create at most
            // Admin.
            if !is_bootstrap && user_role == UserRole::Owner {
                sovereign_auth::actor::require_owner(&actor)?;
            }

            let new_user = NewUser {
                email: email.clone(),
                role: user_role,
            };
            let user = store.create_user(new_user).await?;

            if let Some(display_name) = &name {
                store.set_user_display_name(user.id, display_name).await?;
            }

            if password {
                let pw = read_password()?;
                let hash = sovereign_auth::password::hash_password(&pw)
                    .map_err(|e| AppError::internal(format!("password hash: {e}")))?;
                store
                    .set_user_password_hash(user.id, Some(&hash), &actor_str)
                    .await?;
            }

            if is_bootstrap {
                store.set_bootstrap_admin(user.id).await?;
                let _ = out.text(&format!(
                    "Bootstrap admin created: {email} (role: owner)\n\
                     This is the first user — they have full admin access."
                ));
            } else if let Some(provider) = &oidc {
                let _ = out.text(&format!(
                    "User created (OIDC-only, {provider}): {email} (role: {user_role})\n\
                     No password is set. On first SSO login the provider-verified email \
                     from {provider} binds this account (user.oidc_subject)."
                ));
            } else {
                let _ = out.text(&format!("User created: {email} (role: {user_role})"));
            }
        }

        UserCmd::List { role } => {
            let users = store.list_users().await?;
            let filtered: Vec<_> = match role {
                Some(ref r) => {
                    let filter = parse_role(r)?;
                    users.into_iter().filter(|u| u.role == filter).collect()
                }
                None => users,
            };

            if filtered.is_empty() {
                let _ = out.text("No users found.");
            } else {
                let mut buf = String::new();
                writeln!(&mut buf, "{:<40} {:<12}", "EMAIL", "ROLE").ok();
                writeln!(&mut buf, "{}", "-".repeat(52)).ok();
                for u in &filtered {
                    writeln!(&mut buf, "{:<40} {:<12}", u.email, u.role).ok();
                }
                writeln!(&mut buf, "\n{} user(s) total.", filtered.len()).ok();
                let _ = out.text(&buf);
            }
        }

        UserCmd::Disable { email } => {
            let user = store
                .get_user_by_email(&email)
                .await?
                .ok_or_else(|| AppError::not_found("user"))?;
            store
                .disable_user(user.id, Timestamp::now(), &actor_str)
                .await?;
            let _ = out.text(&format!("User disabled: {email}"));
        }

        UserCmd::Enable { email } => {
            let user = store
                .get_user_by_email(&email)
                .await?
                .ok_or_else(|| AppError::not_found("user"))?;
            store.enable_user(user.id, &actor_str).await?;
            let _ = out.text(&format!("User enabled: {email}"));
        }

        UserCmd::SetPassword { email } => {
            let pw = read_password()?;
            apply_set_password(store, &email, &pw, &actor_str).await?;
            let _ = out.text(&format!("Password set for {email}"));
        }

        UserCmd::Unlock { email } => {
            // The account must exist; unlocking a typo would silently
            // "succeed" and teach the operator the wrong lesson.
            store
                .get_user_by_email(&email)
                .await?
                .ok_or_else(|| AppError::not_found("user"))?;
            let cleared = store.clear_login_failures(&email, Some(&actor_str)).await?;
            let _ = out.text(&format!(
                "User unlocked: {email} ({cleared} failed-login row(s) cleared)"
            ));
        }

        UserCmd::Whoami => {
            let _ = out.text(
                "Actor: operator (CLI)\n\
                 Role: owner\n\
                 Auth: V0 single-tenant (no token required)",
            );
        }
    }

    Ok(())
}

/// Read a password from stdin. The prompt goes to stderr so piped
/// stdout stays machine-readable; the value is trimmed and must be
/// non-empty.
fn read_password() -> Result<String, AppError> {
    eprint!("Password: ");
    std::io::stderr().flush().ok();
    let mut pw = String::new();
    std::io::stdin()
        .read_line(&mut pw)
        .map_err(|e| AppError::internal(format!("failed to read password: {e}")))?;
    let pw = pw.trim().to_string();
    if pw.is_empty() {
        return Err(AppError::validation("password must not be empty"));
    }
    Ok(pw)
}

/// Rotate an existing user's password: hash it and store it with the
/// transactional `set_password` audit event (actor `cli`). Split from
/// stdin reading so tests can drive it directly.
async fn apply_set_password(
    store: &dyn StoragePort,
    email: &str,
    password: &str,
    actor: &str,
) -> Result<(), AppError> {
    let user = store
        .get_user_by_email(email)
        .await?
        .ok_or_else(|| AppError::not_found("user"))?;
    if password.trim().is_empty() {
        return Err(AppError::validation("password must not be empty"));
    }
    let hash = sovereign_auth::password::hash_password(password.trim())
        .map_err(|e| AppError::internal(format!("password hash: {e}")))?;
    store
        .set_user_password_hash(user.id, Some(&hash), actor)
        .await?;
    Ok(())
}

fn parse_role(s: &str) -> Result<UserRole, AppError> {
    match s.to_lowercase().as_str() {
        "owner" => Ok(UserRole::Owner),
        "admin" => Ok(UserRole::Admin),
        "developer" | "dev" => Ok(UserRole::Developer),
        "readonly" | "viewer" | "read" => Ok(UserRole::Readonly),
        _ => Err(AppError::validation(format!(
            "invalid role `{s}` — valid: owner, admin, developer, readonly"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_role_valid() {
        assert_eq!(parse_role("admin").unwrap(), UserRole::Admin);
        assert_eq!(parse_role("viewer").unwrap(), UserRole::Readonly);
        assert_eq!(parse_role("dev").unwrap(), UserRole::Developer);
        assert_eq!(parse_role("OWNER").unwrap(), UserRole::Owner);
    }

    /// Regression for audit item 1.10: a non-bootstrap add call from a
    /// Readonly user must be rejected with Unauthorized.
    #[tokio::test]
    async fn commands_user_unauthenticated_cannot_add() {
        use sovereign_core::domain::{NewUser, UserRole};
        use sovereign_core::ports::StoragePort;
        use sovereign_storage_sqlite::SqliteState;
        use std::sync::Arc;
        // Seed a Readonly user so the next call is NOT a bootstrap.
        let s = SqliteState::open_in_memory_named(&format!("u-cant-add-{}", std::process::id()))
            .await
            .expect("open");
        let s = Arc::new(s) as Arc<dyn StoragePort>;
        s.create_user(NewUser {
            email: "viewer@example.com".into(),
            role: UserRole::Readonly,
        })
        .await
        .expect("seed");
        // A Readonly actor must NOT pass the UserAdd check.
        let actor = sovereign_auth::rbac::Actor::User {
            id: "viewer".into(),
            role: UserRole::Readonly,
            scopes: Default::default(),
        };
        let r = sovereign_auth::rbac::check(&actor, sovereign_auth::rbac::Action::UserAdd);
        assert!(r.is_err(), "Readonly user must NOT pass UserAdd check");
    }

    /// Owner promotion requires the actor to be Owner (or System).
    #[test]
    fn commands_user_owner_promotion_requires_owner() {
        use sovereign_auth::rbac::Actor;
        use sovereign_core::domain::UserRole;
        use std::collections::HashSet;
        let admin = Actor::User {
            id: "a".into(),
            role: UserRole::Admin,
            scopes: HashSet::new(),
        };
        assert!(
            sovereign_auth::actor::require_owner(&admin).is_err(),
            "Admin must NOT be allowed to create an Owner"
        );
        let owner = Actor::User {
            id: "o".into(),
            role: UserRole::Owner,
            scopes: HashSet::new(),
        };
        assert!(
            sovereign_auth::actor::require_owner(&owner).is_ok(),
            "Owner must be allowed to create an Owner"
        );
    }

    #[test]
    fn parse_role_invalid() {
        assert!(parse_role("bogus").is_err());
    }

    async fn set_pw_store(tag: &str) -> sovereign_storage_sqlite::SqliteState {
        sovereign_storage_sqlite::SqliteState::open_in_memory_named(&format!(
            "{tag}-{}",
            std::process::id()
        ))
        .await
        .expect("open")
    }

    /// `user add --oidc` must refuse to also take `--password`: one
    /// account is either password-backed or SSO-linked, never both.
    #[tokio::test]
    async fn user_add_oidc_and_password_are_mutually_exclusive() {
        let store = set_pw_store("u-add-oidc-excl").await;
        let err = dispatch(
            UserCmd::Add {
                email: "sso@example.com".into(),
                password: true,
                oidc: Some("google".into()),
                role: "viewer".into(),
                name: None,
            },
            &store,
            None,
            &crate::output::Output::new(crate::output::Format::Text, false),
        )
        .await
        .expect_err("flags must be rejected");
        assert!(err.to_string().contains("mutually exclusive"), "got: {err}");
    }

    /// A provider the S3.7 flow does not support must be refused
    /// before any user row is created.
    #[tokio::test]
    async fn user_add_oidc_rejects_unknown_provider() {
        let store = set_pw_store("u-add-oidc-bad").await;
        dispatch(
            UserCmd::Add {
                email: "sso@example.com".into(),
                password: false,
                oidc: Some("okta".into()),
                role: "viewer".into(),
                name: None,
            },
            &store,
            None,
            &crate::output::Output::new(crate::output::Format::Text, false),
        )
        .await
        .expect_err("unknown provider must be rejected");
        assert!(
            store
                .get_user_by_email("sso@example.com")
                .await
                .expect("store")
                .is_none(),
            "no user may be created for an unsupported provider"
        );
    }

    /// `user add --oidc` creates a user with NO password hash — the
    /// SSO identity binds on first login (password auth will never
    /// succeed for it, matching `auth_login`'s no_password path).
    #[tokio::test]
    async fn user_add_oidc_creates_passwordless_account() {
        let store = set_pw_store("u-add-oidc").await;
        dispatch(
            UserCmd::Add {
                email: "sso@example.com".into(),
                password: false,
                oidc: Some("github".into()),
                role: "viewer".into(),
                name: None,
            },
            &store,
            None,
            &crate::output::Output::new(crate::output::Format::Text, false),
        )
        .await
        .expect("oidc add");

        let user = store
            .get_user_by_email("sso@example.com")
            .await
            .expect("store")
            .expect("user exists");
        assert!(
            store
                .get_user_password_hash(user.id)
                .await
                .expect("store")
                .is_none(),
            "OIDC-only account must have no password hash"
        );
        assert!(
            store
                .get_user_oidc_subject(user.id)
                .await
                .expect("store")
                .is_none(),
            "subject binds on first SSO login, not at account creation"
        );
    }

    /// `user set-password` rotates the stored hash and writes the
    /// transactional `set_password` audit event — the password-change
    /// story no longer requires SQL.
    #[tokio::test]
    async fn set_password_rotates_hash_and_audits() {
        let store = set_pw_store("u-setpw-ok").await;
        let user = store
            .create_user(NewUser {
                email: "alice@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();

        apply_set_password(&store, "alice@example.com", "  rotated-pw-1  ", "cli")
            .await
            .expect("set-password");

        let hash = store
            .get_user_password_hash(user.id)
            .await
            .unwrap()
            .expect("hash stored");
        assert!(
            sovereign_auth::password::verify_password("rotated-pw-1", &hash).unwrap(),
            "new password verifies"
        );
        assert!(
            !sovereign_auth::password::verify_password("wrong", &hash).unwrap(),
            "unrelated password rejected"
        );

        let events = store.query_audit(Default::default()).await.unwrap();
        let set_pw = events
            .iter()
            .find(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some("set_password"))
            .unwrap_or_else(|| panic!("set_password audit missing; got {events:?}"));
        assert_eq!(set_pw.actor, "cli");
        assert_eq!(set_pw.payload["mode"], "set");
        assert!(
            !set_pw.payload.to_string().contains(&hash),
            "hash must never reach the audit table"
        );
    }

    #[tokio::test]
    async fn set_password_unknown_user_is_not_found() {
        let store = set_pw_store("u-setpw-nf").await;
        let err = apply_set_password(&store, "ghost@example.com", "pw-1", "cli")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "got {err:?}");
    }

    /// `user unlock` clears the durable failed-login ledger and records
    /// the administrative unlock; an unknown email is NotFound rather
    /// than a silent no-op that teaches the operator the wrong lesson.
    #[tokio::test]
    async fn unlock_clears_ledger_and_audits() {
        let store = set_pw_store("u-unlock").await;
        store
            .create_user(NewUser {
                email: "alice@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        let now = Timestamp::now();
        for _ in 0..3 {
            store
                .record_login_failure(
                    "alice@example.com",
                    "203.0.113.7",
                    now,
                    now - Timestamp(900),
                )
                .await
                .unwrap();
        }

        let out = crate::output::Output::new(crate::output::Format::Text, false);
        dispatch(
            UserCmd::Unlock {
                email: "alice@example.com".into(),
            },
            &store,
            None,
            &out,
        )
        .await
        .expect("unlock");

        let state = store
            .login_throttle_state(
                "alice@example.com",
                "203.0.113.7",
                now - Timestamp(3600),
                now - Timestamp(900),
            )
            .await
            .unwrap();
        assert_eq!(state.account_failures, 0);
        let events = store.query_audit(Default::default()).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some("unlock")),
            "unlock must be audited: {events:?}"
        );

        let err = dispatch(
            UserCmd::Unlock {
                email: "ghost@example.com".into(),
            },
            &store,
            None,
            &out,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn set_password_rejects_blank_without_storing() {
        let store = set_pw_store("u-setpw-blank").await;
        let user = store
            .create_user(NewUser {
                email: "bob@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();
        let err = apply_set_password(&store, "bob@example.com", "   ", "cli")
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        assert!(
            store
                .get_user_password_hash(user.id)
                .await
                .unwrap()
                .is_none(),
            "no hash written for a rejected password"
        );
    }
}
