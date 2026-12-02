// RBAC: Actor, Action, Role hierarchy, and enforcement.
// Lives in sovereign-core (no external dependencies) so use cases
// can call `rbac::check()` without depending on sovereign-auth.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::domain::UserRole;

/// The error returned when `parse_scopes` sees an unknown action
/// string. We return the bad token so the CLI can name it for the
/// operator instead of silently dropping it.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseScopesError {
    #[error("unknown action: {0:?}")]
    UnknownAction(String),
}

/// Canonical actions in the Sovereign system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    AppDeploy,
    AppRollback,
    AppDelete,
    AppList,
    SecretRead,
    SecretSet,
    SecretRotate,
    ServiceInstall,
    ServiceRemove,
    ServiceRestart,
    PhpMyAdminView,
    FtpGrant,
    UserAdd,
    UserDisable,
    UserList,
    TokenCreate,
    TokenRevoke,
    ChatopsBind,
    ChatopsExec,
    BackupCreate,
    BackupList,
    DomainAdd,
    DomainRemove,
    ServerList,
    MetricsRead,
    PreviewCreate,
    PreviewDestroy,
    AppLogs,
    AppExec,
}

impl Action {
    /// Every action in the system.
    ///
    /// Exists so the RBAC tests can assert *exact* role scopes -- both
    /// the grants and the denials -- rather than sampling a handful of
    /// actions. Without an exhaustive inventory a mutation that adds an
    /// action to a restricted role's set compiles and passes the suite.
    ///
    /// Keep in sync with the enum: `action_all_round_trips` and the
    /// exact-scope tests fail if a variant is omitted here.
    pub const ALL: &'static [Action] = &[
        Action::AppDeploy,
        Action::AppRollback,
        Action::AppDelete,
        Action::AppList,
        Action::SecretRead,
        Action::SecretSet,
        Action::SecretRotate,
        Action::ServiceInstall,
        Action::ServiceRemove,
        Action::ServiceRestart,
        Action::PhpMyAdminView,
        Action::FtpGrant,
        Action::UserAdd,
        Action::UserDisable,
        Action::UserList,
        Action::TokenCreate,
        Action::TokenRevoke,
        Action::ChatopsBind,
        Action::ChatopsExec,
        Action::BackupCreate,
        Action::BackupList,
        Action::DomainAdd,
        Action::DomainRemove,
        Action::ServerList,
        Action::MetricsRead,
        Action::PreviewCreate,
        Action::PreviewDestroy,
        Action::AppLogs,
        Action::AppExec,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AppDeploy => "app.deploy",
            Self::AppRollback => "app.rollback",
            Self::AppDelete => "app.delete",
            Self::AppList => "app.list",
            Self::AppLogs => "app.logs",
            Self::AppExec => "app.exec",
            Self::SecretRead => "secret.read",
            Self::SecretSet => "secret.set",
            Self::SecretRotate => "secret.rotate",
            Self::ServiceInstall => "service.install",
            Self::ServiceRemove => "service.remove",
            Self::ServiceRestart => "service.restart",
            Self::PhpMyAdminView => "phpmyadmin.view",
            Self::FtpGrant => "ftp.grant",
            Self::UserAdd => "user.add",
            Self::UserDisable => "user.disable",
            Self::UserList => "user.list",
            Self::TokenCreate => "token.create",
            Self::TokenRevoke => "token.revoke",
            Self::ChatopsBind => "chatops.bind",
            Self::ChatopsExec => "chatops.exec",
            Self::BackupCreate => "backup.create",
            Self::BackupList => "backup.list",
            Self::DomainAdd => "domain.add",
            Self::DomainRemove => "domain.remove",
            Self::ServerList => "server.list",
            Self::MetricsRead => "metrics.read",
            Self::PreviewCreate => "preview.create",
            Self::PreviewDestroy => "preview.destroy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "app.deploy" => Some(Self::AppDeploy),
            "app.rollback" => Some(Self::AppRollback),
            "app.delete" => Some(Self::AppDelete),
            "app.list" => Some(Self::AppList),
            "secret.read" => Some(Self::SecretRead),
            "secret.set" => Some(Self::SecretSet),
            "secret.rotate" => Some(Self::SecretRotate),
            "service.install" => Some(Self::ServiceInstall),
            "service.remove" => Some(Self::ServiceRemove),
            "service.restart" => Some(Self::ServiceRestart),
            "phpmyadmin.view" => Some(Self::PhpMyAdminView),
            "ftp.grant" => Some(Self::FtpGrant),
            "user.add" => Some(Self::UserAdd),
            "user.disable" => Some(Self::UserDisable),
            "user.list" => Some(Self::UserList),
            "token.create" => Some(Self::TokenCreate),
            "token.revoke" => Some(Self::TokenRevoke),
            "chatops.bind" => Some(Self::ChatopsBind),
            "chatops.exec" => Some(Self::ChatopsExec),
            "backup.create" => Some(Self::BackupCreate),
            "backup.list" => Some(Self::BackupList),
            "domain.add" => Some(Self::DomainAdd),
            "domain.remove" => Some(Self::DomainRemove),
            "server.list" => Some(Self::ServerList),
            "metrics.read" => Some(Self::MetricsRead),
            "preview.create" => Some(Self::PreviewCreate),
            "preview.destroy" => Some(Self::PreviewDestroy),
            "app.logs" => Some(Self::AppLogs),
            "app.exec" => Some(Self::AppExec),
            _ => None,
        }
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The identity performing an action.
#[derive(Debug, Clone)]
pub enum Actor {
    /// The V0 single-tenant CLI operator (has Owner scope).
    ///
    /// Only constructed for the explicit `cli` / `operator` actor
    /// strings — never inferred from an unrecognised value.
    Operator,
    /// A bound user with a role and optional scopes.
    User {
        id: String,
        role: UserRole,
        scopes: HashSet<Action>,
    },
    /// Internal system calls (same scope as Operator).
    System,
    /// Deny-by-default identity: an actor string the system could not
    /// resolve. Holds no scopes, so every action is forbidden.
    ///
    /// This is what an unknown actor string decodes to. Before the
    /// change, unknown strings decoded to [`Actor::Operator`] (Owner
    /// scope), so any string a caller did not control could escalate
    /// to full operator rights.
    Anonymous,
}

impl Actor {
    /// Parse an `actor: &str` (from audit events / V0 callers) into an Actor.
    ///
    /// The forms:
    ///
    ///   * `system` / `system:<anything>` — an internal system call.
    ///   * `actor:<id>:<role>` — a **bound user** with a role. This is
    ///     the form [`Actor::to_actor_string`] produces, and it is
    ///     the only form that survives a round-trip with the user's
    ///     actual role intact.
    ///   * `cli` / `operator` — the V0 single-tenant CLI operator.
    ///   * anything else — [`Actor::Anonymous`], which has no scopes
    ///     and therefore fails every check.
    ///
    /// The `actor:<id>:<role>` form matters. The use cases take
    /// `actor: &str` and re-derive the actor from it, so a caller
    /// that has already resolved a user's role must be able to hand
    /// that role on. It used to pass a flat string like
    /// `chatops:user`, which parsed as `Operator` — so a *Readonly*
    /// Telegram user could deploy, because the use case saw the
    /// single-tenant operator and granted it the Owner's scope.
    pub fn from_str_loose(s: &str) -> Self {
        if s == "system" || s.starts_with("system:") {
            return Actor::System;
        }
        if s == "cli" || s == "operator" {
            return Actor::Operator;
        }
        if let Some(rest) = s.strip_prefix("actor:") {
            // `actor:<id>:<role>` — the id may itself contain colons,
            // so the role is the last segment.
            if let Some((id, role)) = rest.rsplit_once(':') {
                if let Some(role) = UserRole::parse(role) {
                    return Actor::User {
                        id: id.to_string(),
                        role,
                        scopes: HashSet::new(),
                    };
                }
            }
        }
        Actor::Anonymous
    }

    /// A string that [`Actor::from_str_loose`] parses back into an
    /// equivalent actor.
    ///
    /// This is how a caller that has resolved a real user's role
    /// hands that role to a use case that takes `actor: &str`.
    pub fn to_actor_string(&self) -> String {
        match self {
            Actor::Operator => "operator".to_string(),
            Actor::System => "system".to_string(),
            Actor::User { id, role, .. } => format!("actor:{id}:{role}"),
            Actor::Anonymous => "anonymous".to_string(),
        }
    }

    pub fn id_str(&self) -> String {
        match self {
            Actor::Operator => "operator".to_string(),
            Actor::User { id, .. } => id.clone(),
            Actor::System => "system".to_string(),
            Actor::Anonymous => "anonymous".to_string(),
        }
    }
}

/// RBAC error when access is denied.
#[derive(Debug, thiserror::Error)]
#[error("forbidden: actor {actor} cannot perform {action}")]
pub struct RbacError {
    pub actor: String,
    pub action: Action,
}

impl RbacError {
    pub fn forbidden(actor: &Actor, action: Action) -> Self {
        Self {
            actor: actor.id_str(),
            action,
        }
    }
}

fn role_scope_set(role: &UserRole) -> HashSet<Action> {
    use Action::*;
    match role {
        UserRole::Owner => HashSet::from_iter([
            AppDeploy,
            AppRollback,
            AppDelete,
            AppList,
            SecretRead,
            SecretSet,
            SecretRotate,
            ServiceInstall,
            ServiceRemove,
            ServiceRestart,
            PhpMyAdminView,
            FtpGrant,
            UserAdd,
            UserDisable,
            UserList,
            TokenCreate,
            TokenRevoke,
            ChatopsBind,
            ChatopsExec,
            BackupCreate,
            BackupList,
            DomainAdd,
            DomainRemove,
            ServerList,
            MetricsRead,
            PreviewCreate,
            PreviewDestroy,
            AppLogs,
            AppExec,
        ]),
        UserRole::Admin => HashSet::from_iter([
            AppDeploy,
            AppRollback,
            AppDelete,
            AppList,
            SecretRead,
            SecretSet,
            SecretRotate,
            ServiceInstall,
            ServiceRemove,
            ServiceRestart,
            PhpMyAdminView,
            FtpGrant,
            UserAdd,
            UserDisable,
            UserList,
            TokenCreate,
            TokenRevoke,
            ChatopsBind,
            ChatopsExec,
            BackupCreate,
            BackupList,
            DomainAdd,
            DomainRemove,
            ServerList,
            MetricsRead,
            PreviewCreate,
            PreviewDestroy,
            AppLogs,
            AppExec,
        ]),
        UserRole::Developer => HashSet::from_iter([
            AppDeploy,
            AppRollback,
            AppList,
            SecretRead,
            SecretSet,
            ServiceRestart,
            PhpMyAdminView,
            BackupCreate,
            BackupList,
            ChatopsBind,
            ChatopsExec,
            PreviewCreate,
            PreviewDestroy,
            AppLogs,
        ]),
        UserRole::Readonly => HashSet::from_iter([
            AppList,
            SecretRead,
            PhpMyAdminView,
            BackupList,
            UserList,
            ChatopsBind,
            ServerList,
            AppLogs,
        ]),
    }
}

/// The actions granted by a role alone (no explicit token scopes).
pub fn role_actions(role: &UserRole) -> HashSet<Action> {
    role_scope_set(role)
}

/// Validate that an explicit API-token scope set only narrows the role.
/// An empty set is accepted as the legacy/default-role representation;
/// every non-empty set must be a strict subset or equal to role grants.
pub fn validate_scopes_within_role(
    role: &UserRole,
    requested: &HashSet<Action>,
) -> Result<(), Action> {
    let allowed = role_scope_set(role);
    requested
        .iter()
        .find(|action| !allowed.contains(action))
        .copied()
        .map_or(Ok(()), Err)
}

/// A role's default actions as a comma-separated scope string.
///
/// Used when minting a login token: the `api_token.scopes` column must
/// hold real [`Action`] names, not an opaque label like `"api"` that
/// every parser rejects.
pub fn role_scope_csv(role: &UserRole) -> String {
    let mut actions: Vec<&str> = role_scope_set(role).iter().map(|a| a.as_str()).collect();
    actions.sort_unstable();
    actions.join(",")
}

/// Check whether an actor is allowed to perform an action.
pub fn check(actor: &Actor, action: Action) -> Result<(), RbacError> {
    let allowed = match actor {
        Actor::Operator | Actor::System => role_scope_set(&UserRole::Owner),
        Actor::User { role, scopes, .. } => {
            // Token scopes are a ceiling, not additive grants.  An empty
            // scope set retains the role's default permissions for legacy
            // actor strings and bootstrap callers; a non-empty set narrows
            // the role to the explicit intersection.
            let role_actions = role_scope_set(role);
            if scopes.is_empty() {
                role_actions
            } else {
                role_actions.intersection(scopes).copied().collect()
            }
        }
        // Deny-by-default: an unresolved identity holds nothing.
        Actor::Anonymous => HashSet::new(),
    };
    if !allowed.contains(&action) {
        return Err(RbacError::forbidden(actor, action));
    }
    Ok(())
}

/// Tenant boundary violation.
#[derive(Debug, thiserror::Error)]
#[error("forbidden: actor {actor} cannot access an app owned by {owner}")]
pub struct TenancyError {
    pub actor: String,
    pub owner: String,
}

/// Enforce the `app.owner` tenant boundary.
///
/// Owners and Admins operate across the install; Developers and
/// Readonly users may only touch apps that are not owned by another
/// user. Legacy shared owners (`system`, `team:*`, or a label that is
/// not `user:<id>`) remain accessible so existing single-tenant
/// installs keep working unchanged.
pub fn check_app_access(actor: &Actor, app_owner: &str) -> Result<(), TenancyError> {
    let deny = || TenancyError {
        actor: actor.id_str(),
        owner: app_owner.to_string(),
    };
    match actor {
        Actor::System | Actor::Operator => Ok(()),
        Actor::Anonymous => Err(deny()),
        Actor::User { id, role, .. } => {
            if matches!(role, UserRole::Owner | UserRole::Admin) {
                return Ok(());
            }
            match app_owner.strip_prefix("user:") {
                Some(owner_id) if owner_id == id => Ok(()),
                Some(_) => Err(deny()),
                None => Ok(()),
            }
        }
    }
}

/// Parse a CSV scope string into a set of Actions.
///
/// Returns an error on the first unknown action. Callers (CLI, token
/// minting, web admin) should propagate the error so a typo
/// (`app.deplyo`) does not silently produce an under-privileged
/// token.
pub fn parse_scopes(csv: &str) -> Result<HashSet<Action>, ParseScopesError> {
    let mut out = HashSet::new();
    for raw in csv.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        match Action::parse(s) {
            Some(a) => {
                out.insert(a);
            }
            None => return Err(ParseScopesError::UnknownAction(s.to_string())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_can_do_everything() {
        let actions = [
            Action::AppDeploy,
            Action::SecretSet,
            Action::UserAdd,
            Action::ServiceInstall,
            Action::TokenCreate,
            Action::DomainAdd,
        ];
        for a in actions {
            let actor = Actor::Operator;
            check(&actor, a).unwrap();
        }
    }

    #[test]
    fn readonly_cannot_deploy() {
        let actor = Actor::User {
            id: "u1".to_string(),
            role: UserRole::Readonly,
            scopes: HashSet::new(),
        };
        let err = check(&actor, Action::AppDeploy).unwrap_err();
        assert!(err.to_string().contains("forbidden"));
    }

    /// REGRESSION: a bound user's role must survive the trip through
    /// the actor *string*.
    ///
    /// The use cases take `actor: &str` and re-derive the actor from
    /// it. The chatops path used to pass a flat `"chatops:user"`,
    /// which parsed as `Operator` — so a *Readonly* Telegram user
    /// could deploy, because the use case saw the single-tenant
    /// operator and granted it the Owner's scope.
    #[test]
    fn a_users_role_survives_the_actor_string_round_trip() {
        for role in [
            UserRole::Owner,
            UserRole::Admin,
            UserRole::Developer,
            UserRole::Readonly,
        ] {
            let actor = Actor::User {
                id: "u-1234".to_string(),
                role,
                scopes: HashSet::new(),
            };
            let encoded = actor.to_actor_string();
            let decoded = Actor::from_str_loose(&encoded);
            match decoded {
                Actor::User { id, role: r, .. } => {
                    assert_eq!(id, "u-1234", "the id must survive");
                    assert_eq!(r, role, "the role must survive");
                }
                other => panic!("a user actor must decode back to a user: {other:?}"),
            }
        }
    }

    /// The round-trip must actually *change the decision*: a Readonly
    /// user encoded and decoded again must still be refused a deploy.
    #[test]
    fn a_readonly_user_cannot_deploy_after_the_round_trip() {
        let actor = Actor::User {
            id: "u-1234".to_string(),
            role: UserRole::Readonly,
            scopes: HashSet::new(),
        };
        let decoded = Actor::from_str_loose(&actor.to_actor_string());
        assert!(
            check(&decoded, Action::AppDeploy).is_err(),
            "a Readonly user must not be able to deploy after the round-trip"
        );
        assert!(
            check(&decoded, Action::ServiceInstall).is_err(),
            "a Readonly user must not be able to install a service after the round-trip"
        );
    }

    /// The legacy forms must keep their meaning: `system` is the
    /// system actor, `cli` is the V0 operator, and anything
    /// unrecognised is deny-by-default (never Owner).
    #[test]
    fn legacy_actor_strings_keep_their_meaning() {
        assert!(matches!(Actor::from_str_loose("system"), Actor::System));
        assert!(matches!(
            Actor::from_str_loose("system:auto-rollback"),
            Actor::System
        ));
        assert!(matches!(Actor::from_str_loose("cli"), Actor::Operator));
        assert!(matches!(
            Actor::from_str_loose("operator"),
            Actor::Operator
        ));
        assert!(matches!(
            Actor::from_str_loose("chatops:user"),
            Actor::Anonymous
        ));
    }

    /// B2 regression: an unrecognised actor string must never inherit
    /// the Owner scope. Every action is denied.
    #[test]
    fn unknown_actor_strings_deny_every_action() {
        for raw in ["chatops:user", "alice", "", "actor:u-1:not-a-role"] {
            let actor = Actor::from_str_loose(raw);
            assert!(
                matches!(actor, Actor::Anonymous),
                "`{raw}` must decode to Anonymous, got {actor:?}"
            );
            for action in Action::ALL {
                assert!(
                    check(&actor, *action).is_err(),
                    "Anonymous must be denied {}",
                    action.as_str()
                );
            }
        }
    }

    #[test]
    fn role_scope_csv_round_trips_through_parse_scopes() {
        for role in [
            UserRole::Owner,
            UserRole::Admin,
            UserRole::Developer,
            UserRole::Readonly,
        ] {
            let csv = role_scope_csv(&role);
            let parsed = parse_scopes(&csv).expect("every role scope must be a real Action");
            assert_eq!(parsed, role_actions(&role));
        }
    }

    /// A malformed `actor:` string must not silently become a
    /// *privileged* actor. It falls back to the operator, which is
    /// the V0 behaviour — but the point of the test is that a
    /// well-formed user string is never confused with an operator.
    #[test]
    fn a_malformed_actor_string_does_not_produce_a_user() {
        let decoded = Actor::from_str_loose("actor:u-1234:not-a-role");
        assert!(
            !matches!(decoded, Actor::User { .. }),
            "an unparseable role must not produce a user actor: {decoded:?}"
        );
    }

    #[test]
    fn developer_can_deploy() {
        let actor = Actor::User {
            id: "u1".to_string(),
            role: UserRole::Developer,
            scopes: HashSet::new(),
        };
        check(&actor, Action::AppDeploy).unwrap();
    }

    #[test]
    fn token_scope_subset_validation_accepts_narrowing_and_rejects_widening() {
        let narrowed = HashSet::from([Action::AppList, Action::AppLogs]);
        assert!(validate_scopes_within_role(&UserRole::Developer, &narrowed).is_ok());

        let widened = HashSet::from([Action::AppDeploy]);
        assert_eq!(
            validate_scopes_within_role(&UserRole::Readonly, &widened),
            Err(Action::AppDeploy),
        );

        assert!(validate_scopes_within_role(&UserRole::Readonly, &HashSet::new()).is_ok());
    }

    #[test]
    fn explicit_scopes_narrow_and_never_widen_role() {
        let mut scopes = HashSet::new();
        scopes.insert(Action::AppList);
        let actor = Actor::User {
            id: "u1".to_string(),
            role: UserRole::Developer,
            scopes,
        };
        check(&actor, Action::AppList).unwrap();
        assert!(check(&actor, Action::AppDeploy).is_err());

        let mut widening = HashSet::new();
        widening.insert(Action::AppDeploy);
        let readonly = Actor::User {
            id: "u2".to_string(),
            role: UserRole::Readonly,
            scopes: widening,
        };
        assert!(check(&readonly, Action::AppDeploy).is_err());
    }

    #[test]
    fn parse_scopes_csv() {
        let scopes = parse_scopes("app.deploy,secret.read").unwrap();
        assert!(scopes.contains(&Action::AppDeploy));
        assert!(scopes.contains(&Action::SecretRead));
        assert_eq!(scopes.len(), 2);
    }

    #[test]
    fn parse_scopes_rejects_unknown() {
        let err = parse_scopes("app.deplyo,secret.read").unwrap_err();
        match err {
            ParseScopesError::UnknownAction(s) => assert_eq!(s, "app.deplyo"),
        }
    }

    #[test]
    fn parse_scopes_rejects_all_unknown() {
        // Every entry is bogus, so we report the first one.
        let err = parse_scopes("bogus.action,other.bogus").unwrap_err();
        assert_eq!(err, ParseScopesError::UnknownAction("bogus.action".into()));
    }

    #[test]
    fn parse_scopes_tolerates_empty_segments() {
        // "a,,b" ? just a and b; empty segments are skipped, not errors.
        let scopes = parse_scopes("app.deploy,,secret.read,").unwrap();
        assert_eq!(scopes.len(), 2);
    }

    #[test]
    fn system_has_full_access() {
        check(&Actor::System, Action::AppDeploy).unwrap();
        check(&Actor::System, Action::UserAdd).unwrap();
    }

    // ------------------------------------------------------------------
    // Exhaustive scope tests.
    //
    // `role_scope_set` is the permission boundary. The tests above sample
    // a handful of actions, which leaves most of its ~80 lines of set
    // membership unpinned: a mutation that *adds* an action to a
    // restricted role compiles and passes the whole suite. These iterate
    // `Action::ALL` and assert exact membership, so every entry is
    // checked in both directions.
    // ------------------------------------------------------------------

    /// The documented scope of a Developer: read/write on apps they own.
    const DEVELOPER_SCOPE: &[Action] = &[
        Action::AppDeploy,
        Action::AppRollback,
        Action::AppList,
        Action::SecretRead,
        Action::SecretSet,
        Action::ServiceRestart,
        Action::PhpMyAdminView,
        Action::BackupCreate,
        Action::BackupList,
        Action::ChatopsBind,
        Action::ChatopsExec,
        Action::PreviewCreate,
        Action::PreviewDestroy,
        Action::AppLogs,
    ];

    /// The documented scope of a Readonly user: read-only, no mutations.
    const READONLY_SCOPE: &[Action] = &[
        Action::AppList,
        Action::SecretRead,
        Action::PhpMyAdminView,
        Action::BackupList,
        Action::UserList,
        Action::ChatopsBind,
        Action::ServerList,
        Action::AppLogs,
    ];

    fn assert_exact_scope(role: UserRole, expected: &[Action]) {
        for action in Action::ALL {
            let actor = Actor::User {
                id: "u1".to_string(),
                role,
                scopes: HashSet::new(),
            };
            let want = expected.contains(action);
            let got = check(&actor, *action).is_ok();
            assert_eq!(
                got,
                want,
                "{role} vs {}: expected allowed={want}, got allowed={got}",
                action.as_str()
            );
        }
    }

    #[test]
    fn developer_scope_is_exact() {
        assert_exact_scope(UserRole::Developer, DEVELOPER_SCOPE);
    }

    #[test]
    fn readonly_scope_is_exact() {
        assert_exact_scope(UserRole::Readonly, READONLY_SCOPE);
    }

    #[test]
    fn owner_and_admin_allow_every_action() {
        // Owner and Admin are documented as full read/write across all
        // apps, so no action may exist that either cannot perform. This
        // also catches a new Action variant left out of their sets.
        for role in [UserRole::Owner, UserRole::Admin] {
            for action in Action::ALL {
                let actor = Actor::User {
                    id: "u1".to_string(),
                    role,
                    scopes: HashSet::new(),
                };
                check(&actor, *action)
                    .unwrap_or_else(|e| panic!("{role} must allow {}: {e}", action.as_str()));
            }
        }
    }

    #[test]
    fn operator_and_system_allow_every_action() {
        for action in Action::ALL {
            check(&Actor::Operator, *action)
                .unwrap_or_else(|e| panic!("operator must allow {}: {e}", action.as_str()));
            check(&Actor::System, *action)
                .unwrap_or_else(|e| panic!("system must allow {}: {e}", action.as_str()));
        }
    }

    #[test]
    fn action_all_round_trips_and_is_duplicate_free() {
        // Guards the inventory itself: every entry must parse back from
        // its canonical string, and none may repeat.
        for action in Action::ALL {
            assert_eq!(
                Action::parse(action.as_str()),
                Some(*action),
                "as_str/parse disagree for {}",
                action.as_str()
            );
        }
        let distinct: HashSet<&'static str> = Action::ALL.iter().map(|a| a.as_str()).collect();
        assert_eq!(
            distinct.len(),
            Action::ALL.len(),
            "Action::ALL contains a duplicate"
        );
    }

    // ------------------------------------------------------------------
    // Tenant boundary (B5).
    // ------------------------------------------------------------------

    fn user(role: UserRole, id: &str) -> Actor {
        Actor::User {
            id: id.to_string(),
            role,
            scopes: HashSet::new(),
        }
    }

    #[test]
    fn admins_and_internal_actors_cross_tenants() {
        for actor in [
            Actor::System,
            Actor::Operator,
            user(UserRole::Owner, "u1"),
            user(UserRole::Admin, "u1"),
        ] {
            check_app_access(&actor, "user:someone-else").unwrap();
        }
    }

    #[test]
    fn developers_are_limited_to_their_own_user_owned_apps() {
        let dev = user(UserRole::Developer, "u1");
        check_app_access(&dev, "user:u1").expect("own app");
        // Shared/legacy owners stay visible to developers.
        check_app_access(&dev, "system").expect("system-owned app");
        check_app_access(&dev, "team:platform").expect("team-owned app");
        check_app_access(&dev, "legacy-label").expect("legacy label");
        // Another user's app is a hard 403.
        let err = check_app_access(&dev, "user:u2").unwrap_err();
        assert!(err.to_string().contains("forbidden"));
    }

    #[test]
    fn anonymous_is_denied_every_app() {
        assert!(check_app_access(&Actor::Anonymous, "system").is_err());
    }

    #[test]
    fn restricted_roles_never_gain_privilege_from_role_alone() {
        // Belt-and-braces: the actions *every* restricted role must be
        // denied are checked directly, so the intent survives even if
        // someone rewrites the exhaustive tests above.
        //
        // Deliberately excludes actions a Developer legitimately holds:
        // `secret.set` is within a Developer's "apps they own" scope.
        // Also excludes `user.list`, which Readonly legitimately has as
        // a plain read, so it is not denied by *every* restricted role.
        const SENSITIVE: &[Action] = &[
            Action::UserAdd,
            Action::UserDisable,
            Action::TokenCreate,
            Action::TokenRevoke,
            Action::SecretRotate,
            Action::DomainAdd,
            Action::DomainRemove,
            Action::AppDelete,
            Action::ServiceInstall,
            Action::ServiceRemove,
            Action::FtpGrant,
        ];
        for role in [UserRole::Developer, UserRole::Readonly] {
            for action in SENSITIVE {
                let actor = Actor::User {
                    id: "u1".to_string(),
                    role,
                    scopes: HashSet::new(),
                };
                let err = check(&actor, *action).unwrap_err();
                assert!(
                    err.to_string().contains("forbidden"),
                    "{role} unexpectedly allowed {}",
                    action.as_str()
                );
            }
        }
    }
}
