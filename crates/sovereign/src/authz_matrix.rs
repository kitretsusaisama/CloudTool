//! T1: the authorization matrix, pinned at the HTTP edge.
//!
//! `crates/sovereign` is binary-only (no lib target), so the plan's
//! `tests/authz_matrix.rs` integration-test deliverable lives in-crate:
//! the router, its tier middleware and `DaemonState` are only reachable
//! from inside the binary. The RBAC permission boundary itself is
//! exhaustively pinned in `sovereign_core::rbac`; this module pins the
//! matrix that actually ships — every role against every route tier —
//! plus the tenant boundary at its real choke point (`start_deploy`).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sovereign_core::domain::{
    AppEnv, AppId, NewApp, NewUser, Strategy, Timestamp, UserRole,
};
use sovereign_core::ports::StoragePort;
use sovereign_core::state::{no_runtime, AppState};
use sovereign_core::use_cases::deploy::{start_deploy, DeployRequest};
use sovereign_storage_sqlite::SqliteState;
use tower::ServiceExt;

use crate::daemon::{router, DaemonState};

async fn daemon_state() -> Arc<DaemonState> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("authz-matrix-{}-{n}", std::process::id());
    let pool = SqliteState::open_in_memory_named(&name).await.unwrap();
    let pool = Arc::new(pool);
    let storage = pool.clone() as Arc<dyn StoragePort>;
    Arc::new(DaemonState {
        started_at: std::time::Instant::now(),
        version: "0.1.0",
        app_state: AppState {
            storage,
            runtime: no_runtime(),
            proxy: None,
            secrets: None,
            backup: None,
            native: None,
            wake: Default::default(),
            db_path: std::path::PathBuf::from(":memory:"),
        },
        jobs: pool as Arc<dyn sovereign_core::ports::JobPort>,
        notification_tx: tokio::sync::broadcast::channel(64).0,
        oidc: crate::daemon_oidc::OidcRuntime::disabled(),
        engine_status: None,
    })
}

/// One live token for a fresh user of `role` with an optional scope CSV.
async fn token_for(state: &Arc<DaemonState>, role: UserRole, scopes: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let user = state
        .app_state
        .storage
        .create_user(NewUser {
            email: format!("matrix-{role}-{n}@example.com"),
            role,
        })
        .await
        .unwrap();
    let (raw, hash) = sovereign_auth::token::generate_token();
    state
        .app_state
        .storage
        .create_api_token(user.id, "matrix", &hash, scopes, Timestamp::now(), None)
        .await
        .unwrap();
    raw
}

async fn call(app: &axum::Router, uri: &str, bearer: Option<&str>) -> StatusCode {
    let mut req = Request::builder().uri(uri);
    if let Some(token) = bearer {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    resp.status()
}

const SERVER_LIST: &str = "/api/v1/agent/servers";
const APP_LIST: &str = "/api/v1/dashboard";
const METRICS: &str = "/metrics";

/// Role x route-tier matrix. The verdicts are the documented role
/// grants: every role may list apps; fleet inventory excludes
/// Developers; metrics is an explicit grant for Developers.
///
/// `Allowed` means only that authorization passed: `/metrics` answers
/// 503 without an installed recorder, which is a handler concern, not
/// an authorization verdict.
#[tokio::test]
async fn role_by_route_tier_matrix_is_exact() {
    #[derive(Clone, Copy, Debug)]
    enum Verdict {
        Allowed,
        Denied,
    }
    use Verdict::{Allowed, Denied};

    let cases: &[(UserRole, &str, &str, Verdict)] = &[
        (UserRole::Owner, "", SERVER_LIST, Allowed),
        (UserRole::Owner, "", APP_LIST, Allowed),
        (UserRole::Owner, "", METRICS, Allowed),
        (UserRole::Admin, "", SERVER_LIST, Allowed),
        (UserRole::Admin, "", APP_LIST, Allowed),
        (UserRole::Admin, "", METRICS, Allowed),
        (UserRole::Developer, "", SERVER_LIST, Denied),
        (UserRole::Developer, "", APP_LIST, Allowed),
        (UserRole::Developer, "", METRICS, Denied),
        (UserRole::Readonly, "", SERVER_LIST, Allowed),
        (UserRole::Readonly, "", APP_LIST, Allowed),
        (UserRole::Readonly, "", METRICS, Denied),
        // An explicit token scope grants above the role.
        (UserRole::Developer, "metrics.read", METRICS, Allowed),
        (UserRole::Readonly, "metrics.read", METRICS, Allowed),
        // Unknown scope names are rejected at token use, not ignored.
        (UserRole::Developer, "not.an.action", APP_LIST, Denied),
    ];

    for (role, scopes, uri, expected) in cases {
        let state = daemon_state().await;
        let raw = token_for(&state, *role, scopes).await;
        let st = call(&router(state), uri, Some(&raw)).await;
        match expected {
            Denied => assert_eq!(
                st,
                StatusCode::FORBIDDEN,
                "role {role} scopes `{scopes}` on {uri} must be denied, got {st}"
            ),
            Allowed => assert!(
                st != StatusCode::UNAUTHORIZED && st != StatusCode::FORBIDDEN,
                "role {role} scopes `{scopes}` on {uri} must pass authorization, got {st}"
            ),
        }
    }
}

/// Deny-default never regresses to allow: no credential and a junk
/// credential are both 401 on every protected tier.
#[tokio::test]
async fn denied_by_default_without_a_valid_credential() {
    for uri in [SERVER_LIST, APP_LIST, METRICS] {
        let state = daemon_state().await;
        let app = router(state);
        assert_eq!(call(&app, uri, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            call(&app, uri, Some("sov_totally_made_up")).await,
            StatusCode::UNAUTHORIZED
        );
    }
}

/// T1 tenant isolation at the storage choke: membership rows never
/// bleed across owners when the caller filters by owner.
#[tokio::test]
async fn apps_are_isolated_per_owner() {
    let state = daemon_state().await;
    let storage = &state.app_state.storage;
    for (name, owner) in [("alpha", "user:u1"), ("beta", "user:u2")] {
        storage
            .create_app(
                NewApp {
                    name: name.to_string(),
                    owner: owner.to_string(),
                    env: AppEnv::Dev,
                    config_yaml: format!("name: {name}"),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
    }

    let mine = storage.list_apps(Some("user:u1")).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].name, "alpha");
    let all = storage.list_apps(None).await.unwrap();
    assert_eq!(all.len(), 2, "unfiltered view is the operator's");
}

/// T1 tenant isolation at the use-case choke the CLI and webhook both
/// go through: a Developer cannot deploy into another user's app, an
/// Admin can, and shared/legacy owners stay open.
#[tokio::test]
async fn deploy_tenancy_refuses_foreign_apps_for_developers() {
    let state = daemon_state().await;
    let storage = &state.app_state.storage;

    let mk_app = |name: &str, owner: &str| NewApp {
        name: name.to_string(),
        owner: owner.to_string(),
        env: AppEnv::Dev,
        config_yaml: format!("name: {name}"),
        ..Default::default()
    };
    let foreign = storage
        .create_app(mk_app("foreign", "user:u1"), "test")
        .await
        .unwrap();
    let shared = storage
        .create_app(mk_app("shared", "team:platform"), "test")
        .await
        .unwrap();

    let req = |app_id: AppId, actor: &str| DeployRequest {
        app_id,
        image_ref: Some("example/app:1".into()),
        strategy: Strategy::Recreate,
        wait: false,
        job_id: None,
        progress: None,
        actor: actor.to_string(),
    };

    // Developer on someone else's app: refused before any side effect.
    let err = start_deploy(
        &state.app_state,
        req(foreign.id, "actor:u2:developer"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, sovereign_core::error::AppError::Unauthorized(_)),
        "expected Unauthorized, got {err:?}"
    );
    assert!(
        storage.list_deployments(foreign.id, 5).await.unwrap().is_empty(),
        "a refused deploy must not create a deployment row"
    );

    // Admin crosses tenants; it then fails on the absent runtime, not
    // on authorization.
    let err = start_deploy(&state.app_state, req(foreign.id, "actor:u3:admin"))
        .await
        .unwrap_err();
    assert!(
        !matches!(err, sovereign_core::error::AppError::Unauthorized(_)),
        "admin must pass the tenant gate, got {err:?}"
    );

    // Shared (`team:*`) apps remain deployable by Developers.
    let err = start_deploy(&state.app_state, req(shared.id, "actor:u2:developer"))
        .await
        .unwrap_err();
    assert!(
        !matches!(err, sovereign_core::error::AppError::Unauthorized(_)),
        "shared apps stay open to Developers, got {err:?}"
    );

    // A role without AppDeploy is refused outright.
    let err = start_deploy(&state.app_state, req(shared.id, "actor:u4:readonly"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        sovereign_core::error::AppError::Unauthorized(_)
    ));
}
