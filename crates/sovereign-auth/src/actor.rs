//! `resolve_actor` — convert a raw bearer token to an `Actor` for
//! RBAC checks.
//!
//! Used by `commands_user`, `commands_token`, and any other CLI
//! surface that needs to authorize the call. The function is
//! non-blocking; it hits the storage port directly.
//!
//! V0 single-tenant semantics: an empty / missing token resolves
//! to `Actor::System` (full access). A real token is hashed with
//! the same SHA-256 + constant-time compare that the auth HTTP
//! layer uses, and the matching `ApiToken` row\'s `scopes` (CSV)
//! is parsed into a `HashSet<Action>` for fine-grained checks.

use std::collections::HashSet;

use sovereign_core::domain::UserId;
use sovereign_core::domain::UserRole;
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_core::rbac::{Action, Actor};

/// Resolve a raw token string to an `Actor`.
///
/// - `None` or empty string -> `Actor::System` (V0 single-tenant bootstrap).
/// - Unknown, expired, malformed, scope-corrupt, orphaned, or
///   soft-disabled tokens -> an `Unauthorized` error. Fail closed: a
///   token the system cannot positively verify never resolves to a
///   privileged actor.
/// - Token that matches a live row -> `Actor::User` with the owning
///   user\'s role and the token\'s CSV scopes parsed into a set.
pub async fn resolve_actor(
    token: Option<&str>,
    store: &dyn StoragePort,
) -> Result<Actor, AppError> {
    let raw = match token {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => return Ok(Actor::System),
    };
    let hash = crate::token::hash_token(raw);
    let all = store.list_all_api_tokens().await?;
    let hit = all.into_iter().find(|t| {
        // Constant-time compare via the same helper the auth layer uses.
        crate::token::verify_token_hash(&hash, &t.hash)
    });
    let Some(token_row) = hit else {
        tracing::warn!("resolve_actor: token did not match any api_token row; denying");
        return Err(AppError::Unauthorized("invalid API token".into()));
    };
    if let Some(exp) = token_row.expires_at {
        if exp.as_secs() <= sovereign_core::domain::Timestamp::now().as_secs() {
            return Err(AppError::Unauthorized("API token expired".into()));
        }
    }
    let user_id = uuid::Uuid::from_slice(&token_row.user_id)
        .map_err(|e| AppError::internal(format!("token.user_id is not a UUID: {e}")))?;
    let user = store
        .get_user(UserId::from(user_id))
        .await?
        .ok_or_else(|| AppError::Unauthorized("token owner no longer exists".into()))?;
    if store.get_user_disabled_at(user.id).await?.is_some() {
        return Err(AppError::Unauthorized("account is disabled".into()));
    }
    let scopes: HashSet<Action> = if token_row.scopes.trim().is_empty() {
        HashSet::new()
    } else {
        sovereign_core::rbac::parse_scopes(&token_row.scopes)
            .map_err(|e| AppError::validation(format!("invalid token scope: {e}")))?
    };
    Ok(Actor::User {
        id: user.id.to_string(),
        role: user.role,
        scopes,
    })
}

/// Helper: refuse unless the actor is `System` (V0 bootstrap) or has
/// the `Owner` role. Used to gate the few operations that are
/// reserved for the bootstrap owner (e.g. creating a new `Owner`).
pub fn require_owner(actor: &Actor) -> Result<(), AppError> {
    match actor {
        Actor::System => Ok(()),
        Actor::User {
            role: UserRole::Owner,
            ..
        } => Ok(()),
        Actor::Operator => Err(AppError::Unauthorized(
            "the V0 operator cannot create a new Owner; run from the bootstrap user".into(),
        )),
        Actor::User { id, .. } => Err(AppError::Unauthorized(format!(
            "actor `{id}` is not Owner; this operation requires the bootstrap owner"
        ))),
        Actor::Anonymous => Err(AppError::Unauthorized(
            "unresolved actor cannot perform an owner-only operation".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{NewUser, UserRole};
    use sovereign_storage_sqlite::SqliteState;
    use std::sync::Arc;

    async fn store() -> Arc<dyn StoragePort> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("auth-test-{pid}-{n}");
        let s = SqliteState::open_in_memory_named(&name)
            .await
            .expect("open in-mem");
        Arc::new(s) as Arc<dyn StoragePort>
    }

    #[tokio::test]
    async fn resolve_actor_none_returns_system() {
        let s = store().await;
        let actor = resolve_actor(None, s.as_ref()).await.expect("resolve");
        assert!(matches!(actor, Actor::System));
    }

    #[tokio::test]
    async fn resolve_actor_empty_returns_system() {
        let s = store().await;
        let actor = resolve_actor(Some("   "), s.as_ref())
            .await
            .expect("resolve");
        assert!(matches!(actor, Actor::System));
    }

    #[tokio::test]
    async fn resolve_actor_unknown_token_is_denied() {
        let s = store().await;
        let err = resolve_actor(Some("definitely-not-a-real-token"), s.as_ref())
            .await
            .expect_err("an unknown token must fail closed");
        assert!(matches!(err, AppError::Unauthorized(_)));
    }

    async fn user_with_token(
        expires_at: Option<sovereign_core::domain::Timestamp>,
        raw: &str,
        hash: &str,
    ) -> (Arc<dyn StoragePort>, sovereign_core::domain::User) {
        let s = store().await;
        let user = s
            .create_user(NewUser {
                email: "u@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .expect("create user");
        s.create_api_token(
            user.id,
            "t",
            hash,
            "app.deploy",
            sovereign_core::domain::Timestamp::now(),
            expires_at,
        )
        .await
        .expect("create token");
        let _ = raw;
        (s, user)
    }

    #[tokio::test]
    async fn resolve_actor_rejects_expired_token() {
        let (raw, hash) = crate::token::generate_token();
        let (s, _u) = user_with_token(
            Some(sovereign_core::domain::Timestamp::now() - sovereign_core::domain::Timestamp(1)),
            &raw,
            &hash,
        )
        .await;
        let err = resolve_actor(Some(&raw), s.as_ref())
            .await
            .expect_err("expired token must fail closed");
        assert!(err.to_string().contains("expired"), "got: {err}");
    }

    #[tokio::test]
    async fn resolve_actor_rejects_disabled_user() {
        let (raw, hash) = crate::token::generate_token();
        let (s, user) = user_with_token(None, &raw, &hash).await;
        s.disable_user(user.id, sovereign_core::domain::Timestamp::now(), "cli")
            .await
            .expect("disable");
        let err = resolve_actor(Some(&raw), s.as_ref())
            .await
            .expect_err("a disabled user's token must fail closed");
        // Disabling revokes the token in the same transaction, so the
        // failure can surface as either "invalid token" or "disabled".
        // Both are Unauthorized; neither is a privileged actor.
        assert!(matches!(err, AppError::Unauthorized(_)), "got: {err}");
    }

    #[tokio::test]
    async fn resolve_actor_known_token_returns_user() {
        let s = store().await;
        let user = s
            .create_user(NewUser {
                email: "owner@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .expect("create user");
        let (raw, hash) = crate::token::generate_token();
        s.create_api_token(
            user.id,
            "test",
            &hash,
            "app.deploy,secret.read",
            sovereign_core::domain::Timestamp::now(),
            None,
        )
        .await
        .expect("create token");
        let actor = resolve_actor(Some(&raw), s.as_ref())
            .await
            .expect("resolve");
        match actor {
            Actor::User { role, scopes, .. } => {
                assert_eq!(role, UserRole::Owner);
                assert!(scopes.contains(&Action::AppDeploy));
                assert!(scopes.contains(&Action::SecretRead));
            }
            other => panic!("expected Actor::User, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn require_owner_accepts_system_and_owner() {
        require_owner(&Actor::System).expect("system ok");
        require_owner(&Actor::User {
            id: "u".into(),
            role: UserRole::Owner,
            scopes: HashSet::new(),
        })
        .expect("owner ok");
    }

    #[tokio::test]
    async fn require_owner_rejects_non_owner() {
        let err = require_owner(&Actor::User {
            id: "u".into(),
            role: UserRole::Admin,
            scopes: HashSet::new(),
        })
        .expect_err("admin should be rejected");
        assert!(err.to_string().contains("not Owner"));
    }
}
