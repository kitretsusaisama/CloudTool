// Token management commands: sovereign token create/list/revoke

use std::fmt::Write;

use sovereign_core::domain::{Timestamp, User};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_core::rbac::{self, Action, Actor};

use crate::cli::TokenCmd;
use crate::output::Output;

/// Hardcoded user ID for V0 single-tenant mode (owner).
const V0_OWNER_EMAIL: &str = "operator@localhost";

pub async fn dispatch(
    cmd: TokenCmd,
    store: &dyn StoragePort,
    token: Option<&str>,
    out: &Output,
) -> Result<(), AppError> {
    // B6: the CLI used to discard the token and act as the V0 owner.
    // Resolve it, then require the action the subcommand needs.
    let actor = sovereign_auth::actor::resolve_actor(token, store).await?;
    let required = match &cmd {
        TokenCmd::Create { .. } | TokenCmd::List => Action::TokenCreate,
        TokenCmd::Revoke { .. } => Action::TokenRevoke,
    };
    rbac::check(&actor, required).map_err(|e| AppError::Unauthorized(e.to_string()))?;

    // Tokens belong to the acting user. The V0 single-tenant CLI (no
    // token) keeps using the synthetic operator account.
    let owner: User = match &actor {
        Actor::User { id, .. } => {
            let uuid = uuid::Uuid::parse_str(id)
                .map_err(|e| AppError::internal(format!("actor id is not a UUID: {e}")))?;
            store
                .get_user(sovereign_core::domain::UserId::from(uuid))
                .await?
                .ok_or_else(|| AppError::Unauthorized("actor no longer exists".into()))?
        }
        _ => match store.get_user_by_email(V0_OWNER_EMAIL).await? {
            Some(u) => u,
            None => {
                let new_user = sovereign_core::domain::NewUser {
                    email: V0_OWNER_EMAIL.to_string(),
                    role: sovereign_core::domain::UserRole::Owner,
                };
                store.create_user(new_user).await?
            }
        },
    };

    match cmd {
        TokenCmd::Create { name, scopes, ttl } => {
            // Reject unknown actions at mint time instead of storing a
            // scope that no parser will ever match.
            let requested_scopes = rbac::parse_scopes(&scopes)
                .map_err(|e| AppError::validation(format!("invalid --scopes: {e}")))?;

            // Decision M1: scopes narrow a role, never widen it.
            // A token's scope set may only contain actions its user's role already grants.
            if let Err(action) = rbac::validate_scopes_within_role(&owner.role, &requested_scopes) {
                return Err(AppError::coded(
                    "scope_exceeds_role",
                    400,
                    format!(
                        "scope exceeds role: action {} is not granted to role {}",
                        action.as_str(),
                        owner.role
                    ),
                ));
            }
            let (token, hash) = sovereign_auth::token::generate_token();
            let expires_at = ttl
                .as_deref()
                .and_then(sovereign_auth::token::parse_ttl)
                .map(|secs| {
                    Timestamp::now() + sovereign_core::domain::Timestamp::from(secs as i64)
                });

            store
                .create_api_token(
                    owner.id,
                    &name,
                    &hash,
                    &scopes,
                    Timestamp::now(),
                    expires_at,
                )
                .await?;

            let mut buf = String::new();
            writeln!(&mut buf, "Token created: {name}").ok();
            writeln!(&mut buf, "Scopes: {scopes}").ok();
            writeln!(&mut buf).ok();
            writeln!(&mut buf, "SOVEREIGN_TOKEN={token}").ok();
            writeln!(&mut buf).ok();
            writeln!(&mut buf, "Save this token — it will not be shown again.").ok();
            let _ = out.text(&buf);
        }

        TokenCmd::List => {
            let tokens = store.list_api_tokens(owner.id).await?;
            if tokens.is_empty() {
                let _ = out.text("No API tokens.");
            } else {
                let mut buf = String::new();
                writeln!(&mut buf, "{:<20} {:<30}", "NAME", "SCOPES").ok();
                writeln!(&mut buf, "{}", "-".repeat(50)).ok();
                for t in &tokens {
                    writeln!(&mut buf, "{:<20} {:<30}", t.name, t.scopes).ok();
                }
                writeln!(&mut buf, "\n{} token(s) total.", tokens.len()).ok();
                let _ = out.text(&buf);
            }
        }

        TokenCmd::Revoke { name } => {
            store
                .delete_api_token(owner.id, &name, &actor.to_actor_string())
                .await?;
            let _ = out.text(&format!("Token revoked: {name}"));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    /// Regression for audit item 1.9: a Readonly actor must NOT be able
    /// to create / list / revoke API tokens.
    fn commands_token_readonly_is_forbidden() {
        use sovereign_auth::rbac::{Action, Actor};
        use sovereign_core::domain::UserRole;
        use std::collections::HashSet;
        let actor = Actor::User {
            id: "u".into(),
            role: UserRole::Readonly,
            scopes: HashSet::new(),
        };
        for action in [Action::TokenCreate, Action::TokenRevoke] {
            let r = sovereign_auth::rbac::check(&actor, action);
            assert!(r.is_err(), "Readonly actor must NOT be allowed to {action}");
        }
    }

    #[test]
    fn v0_owner_email_is_valid() {
        assert!(super::V0_OWNER_EMAIL.contains('@'));
    }
}
