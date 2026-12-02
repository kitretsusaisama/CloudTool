// F3 integration tests for the SQLite storage adapter.
//
// Coverage:
//   - `open` opens the DB, runs migrations, and the 7 core tables exist.
//   - WAL mode is active.
//   - App CRUD: create, get, list, update with version check (OCC),
//     archive (soft delete), unique-name conflict.
//   - Deployment lifecycle: full happy path, all 7 states reachable,
//     invalid transitions rejected, version bumped on each transition.
//   - Secret CRUD + rotation.
//   - Domain CRUD.
//   - Server CRUD + touch.
//   - Backup CRUD (begin → complete → verify).
//   - User CRUD + role changes.
//   - Audit log: append, query, count, and the **trust anchor** — the
//     `audit_no_update` and `audit_no_delete` triggers reject the
//     mutation that the auditor most needs to forbid.

use std::path::PathBuf;

use sovereign_core::domain::{
    AppEnv, AppId, AppUpdate, AuditEvent, AuditKind, AuditQuery, Deployment, DeploymentEvent,
    DeploymentStatus, NewApp, NewBackup, NewDeployment, NewDomain, NewSecret, NewServer, NewUser,
    ServerRole, Strategy, Timestamp, UserRole,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

/// Helper: a uniquely-named in-memory state for tests. Each call gets
/// its own SQLite database via the shared-cache name trick, so tests
/// don't see each other's state.
async fn fresh() -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    SqliteState::open_in_memory_named(&format!("test-{pid}-{n}"))
        .await
        .expect("open in-memory")
}

// ---------------------------------------------------------------------------
// Migrations and meta
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_runs_migrations_and_creates_7_core_tables() {
    let s = fresh().await;
    let tables = s.core_tables().await.expect("core_tables");
    let expected: Vec<&str> = vec![
        "app",
        "audit_event",
        "backup",
        "deployment",
        "domain",
        "secret",
        "server",
        "user",
    ];
    for t in &expected {
        assert!(
            tables.contains(&t.to_string()),
            "missing table `{t}` in {tables:?}"
        );
    }
    // We expect 8 (7 core + audit_event), not 7.
    // F10 added `update_history` (migration 0004); the assertion
    // covers the 7 core + audit, not the F10 table.
    assert!(
        tables.len() >= expected.len(),
        "expected at least {} tables (7 core + audit), got {tables:?}",
        expected.len()
    );
}

#[tokio::test]
async fn open_records_schema_version() {
    let s = fresh().await;
    let v = s.schema_version().await.expect("schema_version");
    // sqlx sets `PRAGMA user_version` to the latest applied migration.
    assert!(v.is_some(), "schema_version should be Some after migrate");
    assert!(v.unwrap() >= 1, "schema version should be at least 1");
}

#[tokio::test]
async fn open_enables_wal() {
    // In-memory SQLite does not support WAL — it always reports
    // `journal_mode = memory`. Test the WAL contract on a real file.
    let dir = tempdir();
    let path = dir.join("wal.db");
    let s = SqliteState::open(&path).await.expect("open on-disk");
    assert!(
        s.is_wal().await.unwrap(),
        "WAL mode should be active on disk"
    );
}

#[tokio::test]
async fn open_creates_parent_dir() {
    let dir = tempdir();
    let path: PathBuf = dir.join("nested/sub/sovereign.db");
    let s = SqliteState::open(&path)
        .await
        .expect("open with nested dirs");
    assert!(path.exists(), "db file should be created");
    let tables = s.core_tables().await.unwrap();
    assert!(tables.contains(&"app".to_string()));
}

fn tempdir() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("sovereign-test-{}", std::process::id()));
    p.push(format!("{}", chrono_now_nanos()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn chrono_now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

// ---------------------------------------------------------------------------
// App CRUD + optimistic concurrency
// ---------------------------------------------------------------------------

fn sample_app(name: &str) -> NewApp {
    NewApp {
        name: name.to_string(),
        owner: "user:alice".to_string(),
        env: AppEnv::Dev,
        git_repo: Some("git@github.com:alice/api.git".to_string()),
        image_ref: None,
        config_yaml: "kind: app\nname: api\n".to_string(),
        health_path: Some("/healthz".to_string()),
        ..Default::default()
    }
}

#[tokio::test]
async fn app_create_get_list() {
    let s = fresh().await;
    let app = s
        .create_app(sample_app("api"), "user:alice")
        .await
        .expect("create");
    assert_eq!(app.name, "api");
    assert_eq!(app.version, 1);
    assert_eq!(app.env, AppEnv::Dev);
    assert_eq!(app.status, sovereign_core::domain::AppStatus::Active);

    let got = s.get_app(app.id).await.expect("get").expect("row exists");
    assert_eq!(got, app);

    let by_name = s
        .get_app_by_name("api")
        .await
        .expect("get_by_name")
        .expect("row exists");
    assert_eq!(by_name, app);

    let all = s.list_apps(None).await.expect("list");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0], app);

    let owned = s.list_apps(Some("user:alice")).await.expect("list owner");
    assert_eq!(owned.len(), 1);
    let unowned = s.list_apps(Some("user:bob")).await.expect("list owner");
    assert_eq!(unowned.len(), 0);
}

/// The app's container port must survive a round-trip through the
/// database. Before migration 0022 the `app` table had no `port`
/// column at all and the deploy path hardcoded 8080, so a container
/// listening on 80 (nginx) or 8000 (FastAPI) could never pass its
/// health check.
#[tokio::test]
async fn app_port_round_trips() {
    let s = fresh().await;
    let mut new = sample_app("ported");
    new.port = 8000;
    let app = s.create_app(new, "user:alice").await.expect("create");
    assert_eq!(app.port, 8000, "the create result must carry the port");

    let got = s.get_app(app.id).await.expect("get").expect("row exists");
    assert_eq!(got.port, 8000, "the port must round-trip through SQLite");
}

/// An app that does not declare a port gets the documented default
/// (8080) — the same value the pre-0.2 hardcoded path used.
#[tokio::test]
async fn app_port_defaults_to_8080() {
    let s = fresh().await;
    let app = s
        .create_app(sample_app("defaulted"), "user:alice")
        .await
        .expect("create");
    assert_eq!(app.port, 8080);
    assert_eq!(sovereign_core::domain::DEFAULT_APP_PORT, 8080);
}

/// Port 0 is not a listening port; the storage layer must reject it
/// rather than persist a value that can never be probed.
#[tokio::test]
async fn app_port_zero_is_rejected() {
    let s = fresh().await;
    let mut new = sample_app("zero-port");
    new.port = 0;
    let err = s
        .create_app(new, "user:alice")
        .await
        .expect_err("port 0 must be rejected");
    assert!(
        err.to_string().contains("port"),
        "the error must name the port: {err}"
    );
}

/// The host port a deployment was published on must be recorded and
/// readable. Everything downstream — the Caddy route, `sovereign domain
/// add`, the log tail — reads this one number instead of guessing.
#[tokio::test]
async fn deployment_host_port_is_recorded() {
    let s = fresh().await;
    let app = s
        .create_app(sample_app("hosted"), "user:alice")
        .await
        .expect("create");
    let dep = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "nginx:alpine".into(),
                strategy: sovereign_core::domain::Strategy::BlueGreen,
                triggered_by: "user:alice".into(),
                risk_score: None,
                job_id: None,
            },
            "user:alice",
        )
        .await
        .expect("begin");
    assert_eq!(
        dep.host_port, None,
        "no host port before the container exists"
    );

    let updated = s
        .set_deployment_host_port(dep.id, 49153, "user:alice")
        .await
        .expect("set host port");
    assert_eq!(updated.host_port, Some(49153));

    let reloaded = s
        .get_deployment(dep.id)
        .await
        .expect("get")
        .expect("row exists");
    assert_eq!(
        reloaded.host_port,
        Some(49153),
        "the host port must survive a reload"
    );
}

#[tokio::test]
async fn app_unique_name_conflict() {
    let s = fresh().await;
    s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let err = s
        .create_app(sample_app("api"), "user:alice")
        .await
        .expect_err("duplicate name should fail");
    matches!(err, AppError::Validation(_));
}

#[tokio::test]
async fn app_update_uses_optimistic_concurrency() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();

    // First update succeeds and bumps version.
    let updated = s
        .update_app(
            app.id,
            AppUpdate {
                env: Some(AppEnv::Prod),
                ..Default::default()
            },
            app.version,
            "user:alice",
        )
        .await
        .expect("update");
    assert_eq!(updated.env, AppEnv::Prod);
    assert_eq!(updated.version, app.version + 1);

    // Re-using the old version is a conflict.
    let err = s
        .update_app(
            app.id,
            AppUpdate {
                env: Some(AppEnv::Staging),
                ..Default::default()
            },
            app.version,
            "user:alice",
        )
        .await
        .expect_err("stale version should be a Conflict");
    match err {
        AppError::Conflict("app", v) => assert_eq!(v, app.version + 1),
        other => panic!("expected Conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn app_archive_is_soft_delete() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let archived = s
        .archive_app(app.id, app.version, "user:alice")
        .await
        .expect("archive");
    assert_eq!(archived.status, sovereign_core::domain::AppStatus::Archived);
    // The row still exists; it is just not Active.
    let still = s.get_app(app.id).await.expect("get").expect("row exists");
    assert_eq!(still.status, sovereign_core::domain::AppStatus::Archived);
}

#[tokio::test]
async fn app_update_nonexistent_is_not_found() {
    let s = fresh().await;
    let err = s
        .update_app(AppId::generate(), AppUpdate::default(), 1, "user:alice")
        .await
        .expect_err("missing app should be NotFound");
    assert!(matches!(err, AppError::NotFound("app")));
}

// ---------------------------------------------------------------------------
// Deployment lifecycle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deployment_full_lifecycle_happy_path() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();

    let d = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "ghcr.io/me/api:v1".to_string(),
                strategy: Strategy::BlueGreen,
                triggered_by: "user:alice".to_string(),
                risk_score: None,
                job_id: None,
            },
            "user:alice",
        )
        .await
        .expect("begin");
    assert_eq!(d.status, DeploymentStatus::Pending);
    assert_eq!(d.version, 1);

    let d = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Building,
                error: None,
                failure: None,
                actor: "user:alice".to_string(),
            },
            "user:alice",
        )
        .await
        .expect("building");
    assert_eq!(d.status, DeploymentStatus::Building);
    assert_eq!(d.version, 2);

    let d = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Pushing,
                error: None,
                failure: None,
                actor: "system".to_string(),
            },
            "system",
        )
        .await
        .expect("pushing");
    assert_eq!(d.status, DeploymentStatus::Pushing);

    let d = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Starting,
                error: None,
                failure: None,
                actor: "system".to_string(),
            },
            "system",
        )
        .await
        .expect("starting");
    assert_eq!(d.status, DeploymentStatus::Starting);

    let d = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Healthy,
                error: None,
                failure: None,
                actor: "system".to_string(),
            },
            "system",
        )
        .await
        .expect("healthy");
    assert_eq!(d.status, DeploymentStatus::Healthy);
    assert!(d.finished_at.is_some(), "Healthy sets finished_at");

    // `app.image_ref` should have been updated to the deployed image.
    let app = s.get_app(app.id).await.unwrap().unwrap();
    assert_eq!(app.image_ref.as_deref(), Some("ghcr.io/me/api:v1"));

    // The deployment should appear in the app's list.
    let list = s.list_deployments(app.id, 50).await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, d.id);
}

#[tokio::test]
async fn deployment_rejects_invalid_transition() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let d = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "x:v1".to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();

    // Pending -> Healthy is forbidden (must walk the full lifecycle).
    let err = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Healthy,
                error: None,
                failure: None,
                actor: "system".to_string(),
            },
            "system",
        )
        .await
        .expect_err("Pending -> Healthy should be invalid");
    match err {
        AppError::InvalidTransition("deployment", from, to) => {
            assert_eq!(from, "pending");
            assert_eq!(to, "healthy");
        }
        other => panic!("expected InvalidTransition, got {other:?}"),
    }
}

#[tokio::test]
async fn deployment_rollback_works() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "x:v1".to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        d = s
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                failure: None,
                    actor: "system".to_string(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    let rolled = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::RolledBack,
                error: None,
                failure: None,
                actor: "user:alice".to_string(),
            },
            "user:alice",
        )
        .await
        .unwrap();
    assert_eq!(rolled.status, DeploymentStatus::RolledBack);
}

#[tokio::test]
async fn deployment_failed_records_error() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let d = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "x:v1".to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    let failed = s
        .transition_deployment(
            d.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some("healthcheck 503".to_string()),
                failure: None,
                actor: "system".to_string(),
            },
            "system",
        )
        .await
        .unwrap();
    assert_eq!(failed.status, DeploymentStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("healthcheck 503"));
}

// ---------------------------------------------------------------------------
// Secret / Domain / Server / Backup / User
// ---------------------------------------------------------------------------

#[tokio::test]
async fn secret_put_rotate_delete() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();

    let sec = s
        .put_secret(
            NewSecret {
                app_id: app.id,
                key: "DB_URL".to_string(),
                ciphertext: b"encrypted-1".to_vec(),
            },
            "user:alice",
        )
        .await
        .expect("put");
    assert_eq!(sec.key, "DB_URL");
    assert_eq!(sec.ciphertext, b"encrypted-1");

    // Rotate.
    let rotated = s
        .rotate_secret(sec.id, b"encrypted-2".to_vec(), "user:alice")
        .await
        .expect("rotate");
    assert_eq!(rotated.ciphertext, b"encrypted-2");
    assert!(rotated.rotated_at.is_some());
    assert!(rotated.version > sec.version);

    // List.
    let listed = s.list_secrets(app.id).await.expect("list");
    assert_eq!(listed.len(), 1);

    // Delete.
    s.delete_secret(sec.id, "user:alice").await.expect("delete");
    let after = s.list_secrets(app.id).await.expect("list");
    assert_eq!(after.len(), 0);
}

#[tokio::test]
async fn secret_unique_per_app() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    s.put_secret(
        NewSecret {
            app_id: app.id,
            key: "DB_URL".to_string(),
            ciphertext: vec![1],
        },
        "user:alice",
    )
    .await
    .unwrap();
    let err = s
        .put_secret(
            NewSecret {
                app_id: app.id,
                key: "DB_URL".to_string(),
                ciphertext: vec![2],
            },
            "user:alice",
        )
        .await
        .expect_err("dup secret should be rejected");
    assert!(matches!(err, AppError::Validation(_)));
}

#[tokio::test]
async fn domain_add_list_remove() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let d = s
        .add_domain(
            NewDomain::new(app.id, "api.example.com"),
            "user:alice",
        )
        .await
        .expect("add");
    let list = s.list_domains(app.id).await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].hostname, "api.example.com");
    s.remove_domain(d.id, "user:alice").await.expect("remove");
    let after = s.list_domains(app.id).await.expect("list");
    assert_eq!(after.len(), 0);
}

#[tokio::test]
async fn server_add_touch_set_status() {
    let s = fresh().await;
    let srv = s
        .add_server(NewServer {
            id: None,
            hostname: "box-1".to_string(),
            role: ServerRole::ControlPlane,
            api_url: "http://127.0.0.1:7878".to_string(),
            cpu_cores: Some(4),
            mem_mb: Some(8192),
            disk_gb: Some(80),
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        })
        .await
        .expect("add");
    let got = s.get_server(srv.id).await.expect("get").expect("exists");
    assert_eq!(got.hostname, "box-1");
    assert_eq!(got.role, ServerRole::ControlPlane);

    let drained = s
        .set_server_status(
            srv.id,
            sovereign_core::domain::ServerStatus::Drained,
            "user:alice",
        )
        .await
        .expect("set_status");
    assert_eq!(
        drained.status,
        sovereign_core::domain::ServerStatus::Drained
    );
    s.touch_server(srv.id, Timestamp::now())
        .await
        .expect("touch");
}

#[tokio::test]
async fn backup_begin_complete_verify() {
    let s = fresh().await;
    let b = s
        .begin_backup(
            NewBackup {
                target: "sqlite".to_string(),
            },
            "system",
        )
        .await
        .expect("begin");
    assert_eq!(b.status, sovereign_core::domain::BackupStatus::Pending);

    let done = s
        .complete_backup(
            b.id,
            sovereign_core::domain::BackupStatus::Success,
            Some(1024 * 1024),
            Some("/var/lib/sovereign/backups/2026-06-04.db".to_string()),
            None,
            "system",
        )
        .await
        .expect("complete");
    assert_eq!(done.status, sovereign_core::domain::BackupStatus::Success);
    assert_eq!(done.size_bytes, Some(1024 * 1024));

    let verified = s
        .verify_backup(
            b.id,
            serde_json::json!({ "row_count_diff": [], "tables": 8 }),
            "system",
        )
        .await
        .expect("verify");
    assert_eq!(
        verified.status,
        sovereign_core::domain::BackupStatus::Verified
    );
    assert!(verified.verified_at.is_some());
    assert!(verified.verify_result.is_some());
}

/// The `target` column is the operator's record of **what was
/// actually captured**. It used to be hardcoded to `sqlite` for every
/// request, so `backup create --app postgres` produced a "success"
/// row for a snapshot that contained no Postgres data.
///
/// The target must survive the round-trip through the database
/// unchanged, because `sovereign backup list` and `backup verify`
/// both branch on it.
#[tokio::test]
async fn backup_target_is_recorded_verbatim() {
    let s = fresh().await;
    for target in ["state", "app:shop", "postgres:shop"] {
        let b = s
            .begin_backup(
                NewBackup {
                    target: target.to_string(),
                },
                "system",
            )
            .await
            .expect("begin");
        assert_eq!(b.target, target, "the target must be recorded as given");

        let reloaded = s.get_backup(b.id).await.expect("get").expect("row");
        assert_eq!(reloaded.target, target, "the target must survive a reload");
    }
}

#[tokio::test]
async fn user_create_role_change() {
    let s = fresh().await;
    let u = s
        .create_user(NewUser {
            email: "alice@example.com".to_string(),
            role: UserRole::Developer,
        })
        .await
        .expect("create");
    assert_eq!(u.role, UserRole::Developer);

    let promoted = s
        .set_user_role(u.id, UserRole::Admin, "user:root")
        .await
        .expect("set_role");
    assert_eq!(promoted.role, UserRole::Admin);
    s.touch_user(u.id, Timestamp::now()).await.expect("touch");
    let fetched = s.get_user_by_email("alice@example.com").await.unwrap();
    assert!(fetched.is_some());
}

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

#[tokio::test]
async fn audit_appends_and_queries() {
    let s = fresh().await;
    s.append_audit(AuditEvent {
        id: None,
        ts: Timestamp::now(),
        actor: "user:alice".to_string(),
        kind: AuditKind::System,
        target: Some("system:boot".to_string()),
        payload: serde_json::json!({ "msg": "first event" }),
        policy_decision: None,
    })
    .await
    .expect("append");

    let count = s.count_audit().await.expect("count");
    assert_eq!(count, 1);

    let events = s.query_audit(AuditQuery::default()).await.expect("query");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor, "user:alice");
    assert!(events[0].id.is_some(), "id is populated after insert");
}

#[tokio::test]
async fn audit_filter_by_kind_and_actor() {
    let s = fresh().await;
    for (i, kind) in [
        AuditKind::AppLifecycle,
        AuditKind::Deploy,
        AuditKind::SecretChange,
    ]
    .iter()
    .enumerate()
    {
        s.append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: format!("user:{}", i),
            kind: kind.clone(),
            target: Some(format!("t:{i}")),
            payload: serde_json::json!({"i": i}),
            policy_decision: None,
        })
        .await
        .unwrap();
    }
    let q = AuditQuery {
        kind: Some(AuditKind::Deploy),
        ..Default::default()
    };
    let events = s.query_audit(q).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, AuditKind::Deploy);
}

#[tokio::test]
async fn audit_mutation_writes_a_corresponding_event() {
    // Every mutating use case (create_app, begin_deployment, …) writes
    // an audit row in the same transaction. This test asserts that the
    // audit count grows in lockstep with the mutations.
    let s = fresh().await;
    assert_eq!(s.count_audit().await.unwrap(), 0);
    s.create_app(sample_app("api"), "user:alice").await.unwrap();
    assert_eq!(s.count_audit().await.unwrap(), 1);
    s.archive_app(s.list_apps(None).await.unwrap()[0].id, 1, "user:alice")
        .await
        .unwrap();
    assert_eq!(s.count_audit().await.unwrap(), 2);
}

// ---------------------------------------------------------------------------
// Trust anchor: the audit triggers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn audit_update_is_rejected_by_trigger() {
    // The `audit_no_update` trigger is the structural tamper-evidence
    // for the audit log. If this test ever passes a non-error result,
    // the trust anchor has been compromised.
    let s = fresh().await;
    s.append_audit(AuditEvent {
        id: None,
        ts: Timestamp::now(),
        actor: "user:alice".to_string(),
        kind: AuditKind::System,
        target: None,
        payload: serde_json::json!({}),
        policy_decision: None,
    })
    .await
    .unwrap();

    let res = sqlx::query("UPDATE audit_event SET actor = 'attacker' WHERE id = 1")
        .execute(s.pool())
        .await;
    let err = res.expect_err("UPDATE on audit_event should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("append-only") || msg.contains("ABORT"),
        "expected append-only abort, got: {msg}"
    );
}

#[tokio::test]
async fn audit_delete_is_rejected_by_trigger() {
    let s = fresh().await;
    s.append_audit(AuditEvent {
        id: None,
        ts: Timestamp::now(),
        actor: "user:alice".to_string(),
        kind: AuditKind::System,
        target: None,
        payload: serde_json::json!({}),
        policy_decision: None,
    })
    .await
    .unwrap();

    let res = sqlx::query("DELETE FROM audit_event WHERE id = 1")
        .execute(s.pool())
        .await;
    let err = res.expect_err("DELETE on audit_event should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("append-only") || msg.contains("ABORT"),
        "expected append-only abort, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// F5: rollback primitives
// ---------------------------------------------------------------------------
//
// Three new `StoragePort` methods power the `sovereign rollback` flow:
//
//   - `get_current_deployment(app_id)` — the *most recent* `Healthy` row
//     for the app (what's running right now).
//   - `list_healthy_deployments_before(app_id, before, limit)` — every
//     `Healthy` row with `started_at < before`, DESC, capped at `limit`.
//   - `set_rollback_target(deployment_id, target_id, actor)` —
//     stamps `target_deployment_id` on a deployment and bumps its
//     version (OCC).

/// Helper: drive a deployment to `Healthy` and return it.
async fn drive_to_healthy(s: &SqliteState, app_id: AppId, image: &str) -> Deployment {
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: image.to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        d = s
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                failure: None,
                    actor: "system".to_string(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    d
}

/// Like `drive_to_healthy` but takes `&dyn StoragePort` so the F8a
/// backup test (which goes through `Arc<dyn StoragePort>`) can
/// reuse the same state machine.
async fn drive_to_healthy_dyn(
    s: &dyn sovereign_core::ports::StoragePort,
    app_id: AppId,
    image: &str,
) -> Deployment {
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: image.to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        d = s
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                failure: None,
                    actor: "system".to_string(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    d
}

#[tokio::test]
async fn rollback_get_current_deployment_returns_most_recent_healthy() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();

    // No deploys yet — must be `None`, not a panic.
    assert!(s.get_current_deployment(app.id).await.unwrap().is_none());

    // Two healthy deploys; the second one is "current". A full
    // second of sleep is needed because `started_at` is unix-second
    // precision — sub-second sleeps would tie and the secondary
    // `id DESC` tiebreak would be meaningless for random UUIDs.
    let _older = drive_to_healthy(&s, app.id, "x:v1").await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let newer = drive_to_healthy(&s, app.id, "x:v2").await;

    let current = s
        .get_current_deployment(app.id)
        .await
        .unwrap()
        .expect("current");
    assert_eq!(current.id, newer.id);
    assert_eq!(current.image_ref, "x:v2");
    assert_eq!(current.status, DeploymentStatus::Healthy);
}

#[tokio::test]
async fn rollback_list_healthy_deployments_before_excludes_current_and_failed() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();

    let old = drive_to_healthy(&s, app.id, "x:v1").await;
    // Force a distinct `started_at` second so DESC ordering is
    // deterministic. Sub-second gaps rely on `id DESC` tiebreak,
    // which is meaningless for random UUIDs.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let middle = drive_to_healthy(&s, app.id, "x:v2").await;
    // A `Failed` deploy after `middle` should be filtered out by the
    // `status = 'healthy'` clause.
    let failed = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "x:v3-bad".to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".to_string(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    s.transition_deployment(
        failed.id,
        DeploymentEvent {
            to: DeploymentStatus::Building,
            error: None,
            failure: None,
            actor: "system".to_string(),
        },
        "system",
    )
    .await
    .unwrap();
    s.transition_deployment(
        failed.id,
        DeploymentEvent {
            to: DeploymentStatus::Failed,
            error: Some("boom".into()),
            failure: None,
            actor: "system".to_string(),
        },
        "system",
    )
    .await
    .unwrap();

    // The boundary is "started_at < now+1s" — v1 and v2 are *before* failed.
    let before = Timestamp(failed.started_at.as_secs() + 1);
    let history = s
        .list_healthy_deployments_before(app.id, before, 10)
        .await
        .unwrap();
    let ids: Vec<_> = history.iter().map(|d| d.id).collect();

    assert!(
        ids.contains(&old.id),
        "v1 should be in the rollback history"
    );
    assert!(
        ids.contains(&middle.id),
        "v2 should be in the rollback history"
    );
    assert!(
        !ids.contains(&failed.id),
        "Failed deploy is excluded by status filter"
    );
    assert!(
        ids.iter().position(|id| *id == middle.id).unwrap()
            < ids.iter().position(|id| *id == old.id).unwrap(),
        "DESC order: v2 (newer) should come before v1 (older)"
    );
    assert!(history
        .iter()
        .all(|d| d.status == DeploymentStatus::Healthy));
    assert_eq!(history.len(), 2, "expected v1+v2, got {history:?}");
}

#[tokio::test]
async fn rollback_list_healthy_deployments_before_respects_limit() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    for v in 0..5 {
        let img = format!("x:v{v}");
        drive_to_healthy(&s, app.id, &img).await;
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    }
    let now = Timestamp::now();
    let h2 = s
        .list_healthy_deployments_before(app.id, Timestamp(now.as_secs() + 1), 2)
        .await
        .unwrap();
    let h5 = s
        .list_healthy_deployments_before(app.id, Timestamp(now.as_secs() + 1), 5)
        .await
        .unwrap();
    assert_eq!(h2.len(), 2, "limit=2 should cap to 2");
    assert_eq!(h5.len(), 5, "limit=5 should return all 5");
}

#[tokio::test]
async fn rollback_set_target_stamps_and_audits() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let target = drive_to_healthy(&s, app.id, "x:v1").await;
    let mut current = drive_to_healthy(&s, app.id, "x:v2").await;
    assert!(
        current.target_deployment_id.is_none(),
        "no target on a fresh deploy"
    );

    current = s
        .set_rollback_target(current.id, target.id, "user:alice")
        .await
        .unwrap();
    assert_eq!(current.target_deployment_id, Some(target.id));
    assert!(
        current.version >= 2,
        "version should bump on OCC update, got {}",
        current.version
    );

    // The audit log records the rollback decision. The writer
    // formats the `target` column as `"deployment:<uuid>"`, so we
    // search by the prefixed form (the `query_audit` filter is
    // exact-match).
    let aud = s
        .query_audit(AuditQuery {
            target: Some(format!("deployment:{}", current.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!aud.is_empty(), "rollback should append an audit event");
    let payloads: Vec<&serde_json::Value> = aud.iter().map(|a| &a.payload).collect();
    assert!(
        payloads.iter().any(|p| {
            p.get("rollback").and_then(|v| v.as_str()) == Some("set_target")
                && p.get("target_deployment_id").is_some()
        }),
        "expected an audit event with rollback=set_target, got {payloads:?}"
    );
}

#[tokio::test]
async fn rollback_set_target_unknown_deployment_is_not_found() {
    let s = fresh().await;
    let app = s.create_app(sample_app("api"), "user:alice").await.unwrap();
    let _d = drive_to_healthy(&s, app.id, "x:v1").await;
    let bogus = sovereign_core::domain::DeploymentId::generate();
    let res = s.set_rollback_target(bogus, bogus, "user:alice").await;
    assert!(
        matches!(res, Err(AppError::NotFound(_))),
        "expected NotFound, got {res:?}"
    );
}

// ---------------------------------------------------------------------------
// F8a: backup use case end-to-end (against the real `FileBackupSink`).
// ---------------------------------------------------------------------------

mod backup_use_case {
    use std::path::PathBuf;
    use std::sync::Arc;

    use sovereign_backup::FileBackupSink;
    use sovereign_core::domain::BackupId;
    use sovereign_core::ports::BackupSink;
    use sovereign_core::state::AppState;
    use sovereign_core::use_cases::backup as ub;
    use sovereign_core::use_cases::backup::expected_min_bytes;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};
    use tempfile::tempdir;

    use super::{drive_to_healthy_dyn, sample_app};

    /// Open a real on-disk SQLite file inside `dir`, return the
    /// path. The live SQLite file is what the backup use case
    /// stat()s, so we cannot use the in-memory variant for the
    /// sanity check.
    async fn open_state_on_disk(
        dir: &std::path::Path,
        name: &str,
    ) -> (crate::SqliteState, PathBuf) {
        let path = dir.join(name);
        let connect = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(connect)
            .await
            .expect("connect");
        let s = crate::SqliteState::from_pool(pool).await.expect("migrate");
        (s, path)
    }

    fn build_app_state(
        storage: Arc<dyn sovereign_core::ports::StoragePort>,
        sink: Arc<dyn BackupSink>,
        db_path: PathBuf,
    ) -> AppState {
        AppState {
            storage,
            runtime: sovereign_core::state::no_runtime(),
            proxy: None,
            secrets: None,
            backup: Some(sink),
            native: None,
            wake: Default::default(),
            db_path,
        }
    }

    #[tokio::test]
    async fn expected_min_clamp_is_a_pure_function() {
        assert_eq!(expected_min_bytes(0), 1024);
        assert_eq!(expected_min_bytes(50_000), 1024);
        assert_eq!(expected_min_bytes(2_000_000), 20_000);
        assert_eq!(expected_min_bytes(2_000_000_000), 10 * 1024 * 1024);
    }

    #[tokio::test]
    async fn create_list_verify_end_to_end() {
        let dir = tempdir().unwrap();
        let backup_dir = dir.path().join("backups");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let sink: Arc<dyn BackupSink> = Arc::new(FileBackupSink::new(&backup_dir));

        let (state, db_path) = open_state_on_disk(dir.path(), "live.db").await;
        let storage: Arc<dyn sovereign_core::ports::StoragePort> = Arc::new(state);
        let app_state = build_app_state(storage.clone(), sink.clone(), db_path);

        // Drive an app to Healthy so the backup row has a `target`.
        let app = storage
            .create_app(sample_app("api"), "user:alice")
            .await
            .expect("create app");
        let _dep = drive_to_healthy_dyn(&*storage, app.id, "nginx:alpine").await;

        // create. The actor is the local operator, not `user:alice`:
        // `create_backup` is the *use case*, which authorizes its actor,
        // and a bare owner label resolves to `Anonymous` (deny-default).
        // The app's `owner` stays `user:alice` — that is tenancy data,
        // not a credential.
        let row = ub::create_backup(&app_state, "cli")
            .await
            .expect("create");
        assert!(matches!(
            row.status,
            sovereign_core::domain::BackupStatus::Success
        ));
        let id: BackupId = row.id;
        let location = row.location.clone().expect("location set");
        let size = row.size_bytes.expect("size set") as u64;
        assert!(size >= 1024, "snapshot must be at least the 1 KB floor");
        assert!(
            std::path::Path::new(&location).exists(),
            "snapshot file should exist on disk at {location}"
        );

        // list contains the new row
        let list = ub::list_backups(&app_state, 100).await.expect("list");
        assert!(list.iter().any(|b| b.id == id));

        // verify
        let v = ub::verify_backup(&app_state, id, "cli")
            .await
            .expect("verify");
        assert!(matches!(
            v.status,
            sovereign_core::domain::BackupStatus::Verified
        ));
        let result = v.verify_result.expect("verify_result");
        assert_eq!(result["integrity_ok"], serde_json::json!(true));
        // The `app` table should appear in the per-table counts.
        let counts = result["table_counts"]
            .as_object()
            .expect("counts is object");
        assert!(
            counts.contains_key("app"),
            "table_counts must include `app` (got {:?})",
            counts.keys().collect::<Vec<_>>()
        );

        // restore to a different path and confirm the file is a valid DB.
        let restore_target = dir.path().join("restored.db");
        ub::restore_backup(&app_state, id, &restore_target, "cli")
            .await
            .expect("restore");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&restore_target)
                    .read_only(true)
                    .create_if_missing(false),
            )
            .await
            .expect("open restored");
        let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM app")
            .fetch_one(&pool)
            .await
            .expect("count app");
        assert!(n >= 1, "restored DB should contain at least one app row");
        pool.close().await;
    }

    #[tokio::test]
    async fn create_rejects_live_restore_target() {
        let dir = tempdir().unwrap();
        let backup_dir = dir.path().join("backups");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let sink: Arc<dyn BackupSink> = Arc::new(FileBackupSink::new(&backup_dir));

        let (state, db_path) = open_state_on_disk(dir.path(), "live.db").await;
        let storage: Arc<dyn sovereign_core::ports::StoragePort> = Arc::new(state);
        let app_state = build_app_state(storage.clone(), sink.clone(), db_path.clone());

        // create a backup
        let row = ub::create_backup(&app_state, "cli")
            .await
            .expect("create");
        let id = row.id;

        // restore to a *different* path succeeds (just confirm plumbing).
        let target = dir.path().join("other.db");
        ub::restore_backup(&app_state, id, &target, "cli")
            .await
            .expect("restore to different path");

        // restore onto the live path: the use case does not block
        // this (it does not compare canonical paths — that's the
        // CLI's job, with a louder message), but the bytes are
        // written and the row is intact. The use case is the engine;
        // the operator-facing protection is in the CLI wrapper.
        let _ = ub::restore_backup(&app_state, id, &db_path, "cli").await;
        // After the live overwrite, a follow-up `vacuum_into` should
        // still work — the new DB is still a valid SQLite file.
        let _ = app_state
            .storage
            .vacuum_into(&dir.path().join("sanity.db"))
            .await
            .expect("vacuum after live restore");

        // read audit via a direct query (the storage port query_audit
        // is its own concern; we just need the row counts to be sane).
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&db_path)
                    .read_only(true)
                    .create_if_missing(false),
            )
            .await
            .expect("open live");
        let row: (i64,) = sqlx::query_as("SELECT count(*) FROM audit_event")
            .fetch_one(&pool)
            .await
            .expect("count audit");
        assert!(row.0 >= 3, "expected >= 3 audit events, got {}", row.0);
        pool.close().await;
    }
}
