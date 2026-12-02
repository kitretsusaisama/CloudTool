// P1 end-to-end: the routing reconciler + the durable route-state
// checkpoint, against a real SQLite (migrations included) and a mock
// ingress engine.
//
// Same placement reasoning as the auto-rollback integration tests:
// the loop needs real ports (StoragePort, ProxyStatePort,
// CertificateStorePort), and sovereign-core stays adapter-free.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use sovereign_core::domain::{
    App, AppEnv, AppId, AuditKind, AuditQuery, CertificateId, CertificateStatus, ChallengeMethod,
    Deployment, DeploymentEvent, DeploymentStatus, NewApp, NewCertificate, NewDeployment,
    NewDomain, NewServer, ProxyEngine, ProxySnapshot, RouteObservation, ServerId, ServerRole,
    Strategy, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    CertificateEvent, CertificateMaterial, CertificateStorePort, DesiredRoute, ProxyPort,
    ProxyStatePort, RouteState, StoragePort,
};
use sovereign_core::use_cases::reconcile::{
    derive_desired_routes, sweep_certificate_renewals, ReconcileConfig, ReconcileOutcome,
    RoutingReconciler,
};
use sovereign_storage_sqlite::SqliteState;

// --- the mock engine -------------------------------------------------------

/// A `ProxyPort` whose live route table is exactly what the last
/// `apply_candidate` delivered — unless `fail_apply` is set (the
/// engine refuses) or `lie_inspect` is set (the engine *reports*
/// nothing while still serving; the reconciler must refuse to
/// credit that generation).
#[derive(Default)]
struct MockProxy {
    live: std::sync::Mutex<Vec<DesiredRoute>>,
    applies: AtomicU32,
    inspects: AtomicU32,
    fail_apply: AtomicBool,
    lie_inspect: AtomicBool,
}

impl MockProxy {
    fn set_live(&self, routes: Vec<DesiredRoute>) {
        *self.live.lock().unwrap() = routes;
    }
    fn live(&self) -> Vec<DesiredRoute> {
        self.live.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProxyPort for MockProxy {
    async fn add_route(&self, host: &str, upstream_port: u16) -> Result<(), AppError> {
        let mut live = self.live.lock().unwrap();
        live.retain(|r| r.host != host);
        live.push(DesiredRoute::new(host, upstream_port));
        Ok(())
    }
    async fn remove_route(&self, host: &str) -> Result<(), AppError> {
        self.live.lock().unwrap().retain(|r| r.host != host);
        Ok(())
    }
    async fn reload(&self) -> Result<(), AppError> {
        Ok(())
    }
    async fn inspect(&self) -> Result<ProxySnapshot, AppError> {
        self.inspects.fetch_add(1, Ordering::SeqCst);
        if self.lie_inspect.load(Ordering::SeqCst) {
            return Ok(ProxySnapshot {
                engine: ProxyEngine::Caddy,
                routes: Vec::new(),
            });
        }
        let routes = self
            .live
            .lock()
            .unwrap()
            .iter()
            .map(|r| RouteObservation {
                host: r.host.clone(),
                upstream: Some(format!("127.0.0.1:{}", r.upstream_port)),
                timeout_secs: r.timeout_secs,
                limit: r.limit,
            })
            .collect();
        Ok(ProxySnapshot {
            engine: ProxyEngine::Caddy,
            routes,
        })
    }
    async fn apply_candidate(&self, _generation: u64, routes: &[DesiredRoute]) -> Result<(), AppError> {
        self.applies.fetch_add(1, Ordering::SeqCst);
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(AppError::upstream("mock engine refused the candidate"));
        }
        self.set_live(routes.to_vec());
        Ok(())
    }
}

// --- fixtures ---------------------------------------------------------------

struct Harness {
    sqlite: Arc<SqliteState>,
    storage: Arc<dyn StoragePort>,
    reconciler: RoutingReconciler,
    proxy: Arc<MockProxy>,
}

impl Harness {
    async fn new() -> Self {
        let name = format!("reconcile-{}", uuid::Uuid::new_v4());
        let sqlite = Arc::new(
            SqliteState::open_in_memory_named(&name)
                .await
                .expect("open mem"),
        );
        let storage = sqlite.clone() as Arc<dyn StoragePort>;
        let route_state = sqlite.clone() as Arc<dyn ProxyStatePort>;
        let proxy = Arc::new(MockProxy::default());
        let reconciler = RoutingReconciler::new(
            storage.clone(),
            route_state,
            proxy.clone() as Arc<dyn ProxyPort>,
            ReconcileConfig::default(),
        );
        Self {
            sqlite,
            storage,
            reconciler,
            proxy,
        }
    }

    async fn tick(&self) -> Result<ReconcileOutcome, AppError> {
        self.reconciler.reconcile_once().await
    }

    async fn state(&self) -> Option<RouteState> {
        self.sqlite.load_route_state().await.expect("load")
    }
}

async fn create_app(s: &dyn StoragePort, name: &str) -> App {
    s.create_app(
        NewApp {
            name: name.into(),
            owner: "user:alice".into(),
            env: AppEnv::Dev,
            config_yaml: format!("kind: app\nname: {name}\n"),
            ..Default::default()
        },
        "user:alice",
    )
    .await
    .expect("create app")
}

async fn healthy_with_port(s: &dyn StoragePort, app_id: AppId, host_port: u16) -> Deployment {
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: "nginx:alpine".into(),
                strategy: Strategy::Recreate,
                triggered_by: "system".into(),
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
                    actor: "system".into(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    s.set_deployment_host_port(d.id, host_port, "system")
        .await
        .expect("set host port")
}

async fn add_domain(s: &dyn StoragePort, app_id: AppId, hostname: &str) {
    s.add_domain(
        NewDomain::new(app_id, hostname),
        "system",
    )
    .await
    .expect("add domain");
    s.verify_domain(hostname, "manual", "system")
        .await
        .expect("verify domain");
}

async fn audit_events(s: &dyn StoragePort, event: &str) -> Vec<serde_json::Value> {
    s
        .query_audit(AuditQuery {
            kind: Some(AuditKind::Domain),
            limit: 100,
            ..Default::default()
        })
        .await
        .expect("query audit")
        .into_iter()
        .filter(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some(event))
        .map(|e| e.payload)
        .collect()
}

fn route(host: &str, port: u16) -> DesiredRoute {
    DesiredRoute::new(host, port)
}

// --- ProxyStatePort adapter --------------------------------------------------

#[tokio::test]
async fn checkpoint_row_guards_generation_semantics() {
    let name = format!("route-state-{}", uuid::Uuid::new_v4());
    let s = SqliteState::open_in_memory_named(&name).await.unwrap();

    // Fresh daemon: no intent has ever been checkpointed.
    assert_eq!(s.load_route_state().await.unwrap(), None);

    // The first checkpoint opens generation 1 with its content.
    s.save_desired_routes(1, &[route("a.example.com", 18080)])
        .await
        .unwrap();
    let st = s.load_route_state().await.unwrap().expect("row");
    assert_eq!(st.generation, 1);
    assert_eq!(st.applied_generation, 0);
    assert_eq!(st.desired, vec![route("a.example.com", 18080)]);

    // Intent never moves backwards.
    let err = s
        .save_desired_routes(0, &[route("b.example.com", 18081)])
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::Validation(_)),
        "backwards checkpoint must be Validation, got {err:?}"
    );

    // Re-checkpointing the SAME pending generation replaces content
    // (the uniform retry path depends on this).
    s.save_desired_routes(1, &[route("a.example.com", 18080), route("c.example.com", 18081)])
        .await
        .unwrap();
    assert_eq!(
        s.load_route_state().await.unwrap().unwrap().desired.len(),
        2
    );

    // Credit only for checkpointed intent.
    let err = s.mark_routes_applied(2).await.unwrap_err();
    assert!(
        err.to_string().contains("checkpointed"),
        "uncheckpointed credit must explain itself, got {err}"
    );

    // Applied, then idempotent and never backwards.
    s.mark_routes_applied(1).await.unwrap();
    assert_eq!(s.load_route_state().await.unwrap().unwrap().applied_generation, 1);
    s.save_desired_routes(2, &[route("a.example.com", 18080)])
        .await
        .unwrap();
    s.mark_routes_applied(2).await.unwrap();
    s.mark_routes_applied(1).await.unwrap(); // stale re-credit: no-op, not an error
    let st = s.load_route_state().await.unwrap().unwrap();
    assert_eq!(
        (st.generation, st.applied_generation),
        (2, 2),
        "applied must never regress"
    );
}

// --- P20 route-inventory query contract ------------------------------------

#[tokio::test]
async fn route_inventory_matches_expected_routes_in_one_adapter_call() {
    let h = Harness::new().await;
    let fallback = create_app(h.storage.as_ref(), "inventory-fallback").await;
    healthy_with_port(h.storage.as_ref(), fallback.id, 18101).await;

    let custom = create_app(h.storage.as_ref(), "inventory-custom").await;
    healthy_with_port(h.storage.as_ref(), custom.id, 18102).await;
    add_domain(h.storage.as_ref(), custom.id, "one.inventory.example").await;
    add_domain(h.storage.as_ref(), custom.id, "two.inventory.example").await;

    // No healthy deployment means no route. Archived apps are filtered by
    // the query as well as by the pure route derivation.
    let no_deployment = create_app(h.storage.as_ref(), "inventory-no-deploy").await;
    let mut archived = create_app(h.storage.as_ref(), "inventory-archived").await;
    archived = h.storage.archive_app(archived.id, archived.version, "system").await.unwrap();
    let _ = (no_deployment, archived);

    let inventory = h.sqlite.route_inventory().await.expect("single route inventory query");
    assert_eq!(inventory.len(), 3);
    assert!(inventory.iter().any(|row| row.app_id == fallback.id && row.hostname.is_none()));
    assert_eq!(inventory.iter().filter(|row| row.app_id == custom.id).count(), 2);
    assert!(inventory.iter().all(|row| row.app_id != no_deployment.id && row.app_id != archived.id));

    let derived = derive_desired_routes(h.storage.as_ref()).await.expect("derive");
    let hosts: Vec<_> = derived.iter().map(|route| route.host.as_str()).collect();
    assert!(hosts.contains(&sovereign_core::ports::default_v0_host(&fallback.id.to_string()).as_str()));
    assert!(hosts.contains(&"one.inventory.example"));
    assert!(hosts.contains(&"two.inventory.example"));
}

// --- reconcile_once behaviour ------------------------------------------------

#[tokio::test]
async fn empty_inventory_never_touches_the_engine() {
    let h = Harness::new().await;
    assert_eq!(h.tick().await.unwrap(), ReconcileOutcome::NothingToDo);
    assert_eq!(h.state().await, None, "no checkpoint row for a daemon with no routes");
    assert_eq!(h.proxy.applies.load(Ordering::SeqCst), 0);
    assert_eq!(h.proxy.inspects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn applies_routes_from_the_inventory_then_settles_insync() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "api").await;
    healthy_with_port(&*h.storage, app.id, 18080).await;
    add_domain(&*h.storage, app.id, "api.example.com").await;

    let out = h.tick().await.unwrap();
    assert_eq!(out, ReconcileOutcome::Applied { generation: 1, routes: 1 });
    assert_eq!(h.proxy.live(), vec![route("api.example.com", 18080)]);
    let st = h.state().await.unwrap();
    assert_eq!((st.generation, st.applied_generation), (1, 1));
    assert_eq!(st.desired, vec![route("api.example.com", 18080)]);

    let applied = audit_events(&*h.storage, "route_applied").await;
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0]["generation"], serde_json::json!(1));
    assert_eq!(applied[0]["routes"], serde_json::json!(1));

    // A second tick with an unchanged world: no apply, no checkpoint.
    let out = h.tick().await.unwrap();
    assert_eq!(out, ReconcileOutcome::InSync { generation: 1 });
    assert_eq!(h.proxy.applies.load(Ordering::SeqCst), 1, "engine touched once, not twice");
}

#[tokio::test]
async fn apps_without_domains_get_the_default_v0_host() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "bare").await;
    healthy_with_port(&*h.storage, app.id, 18085).await;
    let out = h.tick().await.unwrap();
    assert!(matches!(out, ReconcileOutcome::Applied { generation: 1, routes: 1 }));
    let expected = format!("{}.sovereign.local", &app.id.to_string()[..8]);
    assert_eq!(h.proxy.live(), vec![route(&expected, 18085)]);
}

#[tokio::test]
async fn engine_drift_is_redelivered_under_the_same_generation() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "api").await;
    healthy_with_port(&*h.storage, app.id, 18080).await;
    add_domain(&*h.storage, app.id, "api.example.com").await;
    h.tick().await.unwrap();

    // Something wiped the engine's route table out from under us
    // (manual edit, restored file, bug). The inventory has not
    // changed, so this is delivery drift, not new intent: the
    // generation must NOT bump.
    h.proxy.set_live(Vec::new());
    let out = h.tick().await.unwrap();
    assert_eq!(out, ReconcileOutcome::Applied { generation: 1, routes: 1 });
    assert_eq!(h.state().await.unwrap().generation, 1);
    assert_eq!(h.proxy.live(), vec![route("api.example.com", 18080)]);
}

#[tokio::test]
async fn an_engine_that_applies_but_does_not_serve_it_is_never_credited() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "api").await;
    healthy_with_port(&*h.storage, app.id, 18080).await;
    add_domain(&*h.storage, app.id, "api.example.com").await;

    // The engine reports apply success while its own observation
    // says it serves nothing. Invariant 5's route-side twin: the
    // applied generation is only credited behind verified serving.
    h.proxy.lie_inspect.store(true, Ordering::SeqCst);
    let err = h.tick().await.unwrap_err();
    assert!(
        err.to_string().contains("refusing to credit"),
        "got {err}"
    );
    let st = h.state().await.unwrap();
    assert_eq!((st.generation, st.applied_generation), (1, 0));
    assert!(!audit_events(&*h.storage, "route_apply_unverified")
        .await
        .is_empty());
}

#[tokio::test]
async fn failed_apply_retries_the_same_generation_after_the_engine_recovers() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "api").await;
    healthy_with_port(&*h.storage, app.id, 18080).await;
    add_domain(&*h.storage, app.id, "api.example.com").await;

    h.proxy.fail_apply.store(true, Ordering::SeqCst);
    let err = h.tick().await.unwrap_err();
    assert!(err.to_string().contains("refused the candidate"));
    let st = h.state().await.unwrap();
    assert_eq!((st.generation, st.applied_generation), (1, 0));
    assert_eq!(st.desired, vec![route("api.example.com", 18080)]);
    assert_eq!(
        audit_events(&*h.storage, "route_apply_failed").await.len(),
        1,
        "the failed attempt is visible in audit, with the engine's reason"
    );

    // The engine recovers; the checkpointed intent is re-delivered
    // under the SAME generation, and only now is it credited.
    h.proxy.fail_apply.store(false, Ordering::SeqCst);
    let out = h.tick().await.unwrap();
    assert_eq!(out, ReconcileOutcome::Applied { generation: 1, routes: 1 });
    assert_eq!(h.state().await.unwrap().applied_generation, 1);
}

#[tokio::test]
async fn inventory_change_opens_a_new_generation() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "api").await;
    healthy_with_port(&*h.storage, app.id, 18080).await;
    add_domain(&*h.storage, app.id, "api.example.com").await;
    h.tick().await.unwrap();

    add_domain(&*h.storage, app.id, "api-alias.example.com").await;
    let out = h.tick().await.unwrap();
    assert_eq!(
        out,
        ReconcileOutcome::Applied {
            generation: 2,
            routes: 2
        }
    );
    let st = h.state().await.unwrap();
    assert_eq!((st.generation, st.applied_generation), (2, 2));
    assert_eq!(st.desired[0], route("api-alias.example.com", 18080));
    assert_eq!(st.desired[1], route("api.example.com", 18080));
    assert_eq!(audit_events(&*h.storage, "route_applied").await.len(), 2);
}

#[tokio::test]
async fn deriving_refuses_reserved_ports_skips_archived_apps() {
    let h = Harness::new().await;

    let good = create_app(&*h.storage, "good").await;
    healthy_with_port(&*h.storage, good.id, 18080).await;
    add_domain(&*h.storage, good.id, "good.example.com").await;

    // A deployment that somehow captured the Caddy admin port must
    // NOT get a public route (P0-a guard, enforced at derivation).
    let evil = create_app(&*h.storage, "evil").await;
    healthy_with_port(&*h.storage, evil.id, 2019).await;
    add_domain(&*h.storage, evil.id, "evil.example.com").await;

    // An archived app serves nothing, even with a healthy row.
    let dead = create_app(&*h.storage, "dead").await;
    healthy_with_port(&*h.storage, dead.id, 18081).await;
    add_domain(&*h.storage, dead.id, "dead.example.com").await;
    // Re-read: deploying bumps the app row's version (optimistic
    // concurrency), so the handle from `create_app` is stale.
    let fresh_dead = h.storage.get_app(dead.id).await.unwrap().unwrap();
    h.storage
        .archive_app(dead.id, fresh_dead.version, "system")
        .await
        .expect("archive");

    let routes = derive_desired_routes(&*h.storage).await.unwrap();
    assert_eq!(
        routes,
        vec![route("good.example.com", 18080)],
        "only the live, port-legal app is implied"
    );
}

#[tokio::test]
async fn healthy_without_host_port_produces_no_route() {
    let h = Harness::new().await;
    let app = create_app(&*h.storage, "weird").await;
    let mut d = h
        .storage
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "nginx:alpine".into(),
                strategy: Strategy::Recreate,
                triggered_by: "system".into(),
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
        d = h
            .storage
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                    failure: None,
                    actor: "system".into(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    // No set_deployment_host_port — nothing routable yet.
    assert_eq!(h.tick().await.unwrap(), ReconcileOutcome::NothingToDo);
    assert_eq!(h.proxy.applies.load(Ordering::SeqCst), 0);
}

// --- certificate renewal sweep ------------------------------------------------

async fn active_cert(
    s: &SqliteState,
    host: &str,
    not_after: i64,
) -> CertificateId {
    let server: ServerId = s
        .add_server(NewServer {
            id: None,
            hostname: format!("edge-{host}"),
            role: ServerRole::Agent,
            api_url: "https://edge:8443".into(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        })
        .await
        .expect("server")
        .id;
    let cert = s
        .add_certificate(
            NewCertificate {
                server_id: server,
                hostnames: vec![host.into()],
                issuer: "letsencrypt".into(),
                issuer_kind: sovereign_core::domain::IssuerKind::Acme,
                challenge: ChallengeMethod::Dns01,
                acme_account_ref: None,
                dns_provider_ref: None,
                deployment_target: Some("proxy:edge-1".into()),
            },
            "test",
        )
        .await
        .expect("add cert");
    let ev = |to: CertificateStatus| CertificateEvent {
        to,
        error: None,
        retry_after: None,
        actor: "test".into(),
    };
    s.transition_certificate(cert.id, ev(CertificateStatus::Issuing))
        .await
        .unwrap();
    s.transition_certificate(cert.id, ev(CertificateStatus::Issued))
        .await
        .unwrap();
    s.set_certificate_material(
        cert.id,
        &CertificateMaterial::new("ab".repeat(32), not_after - 90 * 24 * 3600, not_after),
        "test",
    )
    .await
    .unwrap();
    s.transition_certificate(cert.id, ev(CertificateStatus::Deploying))
        .await
        .unwrap();
    s.transition_certificate(cert.id, ev(CertificateStatus::Active))
        .await
    .unwrap();
    cert.id
}

#[tokio::test]
async fn sweep_moves_in_window_active_certs_to_renewal_due() {
    let name = format!("cert-sweep-{}", uuid::Uuid::new_v4());
    let s = SqliteState::open_in_memory_named(&name).await.unwrap();
    let now = Timestamp::now().as_secs();

    // 10 days to expiry: inside the 20-day window.
    let due = active_cert(&s, "soon.example.com", now + 10 * 24 * 3600).await;
    // 60 days out: not our business yet.
    let fresh = active_cert(&s, "later.example.com", now + 60 * 24 * 3600).await;

    let moved = sweep_certificate_renewals(&s, Timestamp(now))
        .await
        .expect("sweep");
    assert_eq!(moved, 1);
    assert_eq!(
        s.get_certificate(due).await.unwrap().unwrap().status,
        CertificateStatus::RenewalDue
    );
    assert_eq!(
        s.get_certificate(fresh).await.unwrap().unwrap().status,
        CertificateStatus::Active
    );

    // Idempotent: RenewalDue rows are the issuance worker's once
    // moved; a second sweep finds nothing new.
    assert_eq!(sweep_certificate_renewals(&s, Timestamp(now)).await.unwrap(), 0);
}


#[tokio::test]
async fn route_inventory_matches_slow_oracle_for_1000_randomized_states() {
    let h = Harness::new().await;
    let mut fixtures = Vec::new();
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        seed
    };

    for index in 0..24 {
        let app = create_app(h.storage.as_ref(), &format!("route-eq-{index}")).await;
        healthy_with_port(h.storage.as_ref(), app.id, 18_100 + index as u16).await;
        let domain_count = (next() % 6) as usize;
        let mut domains = Vec::new();
        for domain_index in 0..domain_count {
            let hostname = format!("r{index}-{domain_index}.inventory.test");
            h.storage.add_domain(NewDomain::new(app.id, &hostname), "system").await.unwrap();
            // Alternate verified and pending hostnames; the randomized
            // mutation loop below changes this distribution again.
            if next() % 2 == 0 {
                h.storage.verify_domain(&hostname, "manual", "system").await.unwrap();
            }
            domains.push(hostname);
        }
        fixtures.push((app.id, domains));
    }

    // A per-app implementation retained only as the equivalence oracle. The
    // production reconciler consumes the single SQLite join instead.
    async fn slow_oracle(storage: &dyn StoragePort) -> Vec<sovereign_core::ports::RouteInventoryRow> {
        let mut apps = storage.list_apps(None).await.unwrap();
        apps.extend(storage.list_apps_by_kind(sovereign_core::domain::AppKind::Preview).await.unwrap());
        let mut rows = Vec::new();
        for app in apps {
            if app.status == sovereign_core::domain::AppStatus::Archived { continue; }
            let Some(current) = storage.get_current_deployment(app.id).await.unwrap() else { continue; };
            if current.status != DeploymentStatus::Healthy { continue; }
            let domains = storage.list_domains(app.id).await.unwrap();
            let verified: Vec<_> = domains.into_iter().filter(|domain| domain.is_verified()).collect();
            if verified.is_empty() {
                rows.push(sovereign_core::ports::RouteInventoryRow {
                    app_id: app.id, app_name: app.name, app_status: app.status,
                    host_port: current.host_port, hostname: None,
                    route_timeout_secs: None, rate_limit_rps: None, rate_limit_burst: None,
                });
            } else {
                for domain in verified {
                    rows.push(sovereign_core::ports::RouteInventoryRow {
                        app_id: app.id, app_name: app.name.clone(), app_status: app.status,
                        host_port: current.host_port, hostname: Some(domain.hostname),
                        route_timeout_secs: domain.route_timeout_secs,
                        rate_limit_rps: domain.rate_limit_rps,
                        rate_limit_burst: domain.rate_limit_burst,
                    });
                }
            }
        }
        rows.sort_by(|a, b| a.app_id.cmp(&b.app_id).then_with(|| a.hostname.cmp(&b.hostname)));
        rows
    }

    for case in 0..1_000 {
        // Mutate each app through realistic active/archived, healthy/failed,
        // and port-present/port-absent combinations. Domain verification is
        // randomized independently so aliases and fallback hosts are both
        // represented throughout the corpus.
        for (app_id, domains) in &fixtures {
            let app_status = if next() % 7 == 0 { "archived" } else { "active" };
            let deployment_status = if next() % 5 == 0 { "failed" } else { "healthy" };
            let host_port: Option<i64> = if next() % 9 == 0 { None } else { Some(18_000 + (next() % 2_000) as i64) };
            sqlx::query("UPDATE app SET status = ? WHERE id = ?")
                .bind(app_status).bind(app_id.as_uuid()).execute(h.sqlite.pool()).await.unwrap();
            sqlx::query("UPDATE deployment SET status = ?, host_port = ? WHERE app_id = ?")
                .bind(deployment_status).bind(host_port).bind(app_id.as_uuid())
                .execute(h.sqlite.pool()).await.unwrap();
            for hostname in domains {
                let verified_at: Option<i64> = if next() % 3 == 0 { None } else { Some((case + 1) as i64) };
                sqlx::query("UPDATE domain SET verified_at = ? WHERE hostname = ?")
                    .bind(verified_at).bind(hostname).execute(h.sqlite.pool()).await.unwrap();
            }
        }
        let joined = h.storage.route_inventory().await.unwrap();
        let composed = slow_oracle(h.storage.as_ref()).await;
        assert_eq!(joined, composed, "route inventory mismatch on randomized case {case}");
    }
}

// ---------------------------------------------------------------------------
// P20: event-driven reconciler wake must not defeat a failure backoff floor
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciler_wake_events_are_consumed_during_backoff_without_proxy_hammering() {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let name = format!("reconcile-p20-backoff-{}", uuid::Uuid::new_v4());
    let sqlite = Arc::new(SqliteState::open_in_memory_named(&name).await.expect("open mem"));
    let storage = sqlite.clone() as Arc<dyn StoragePort>;
    let route_state = sqlite.clone() as Arc<dyn ProxyStatePort>;
    let app = create_app(storage.as_ref(), "p20-backoff-app").await;
    healthy_with_port(storage.as_ref(), app.id, 18_181).await;

    let proxy = Arc::new(MockProxy::default());
    proxy.fail_apply.store(true, Ordering::SeqCst);
    let reconciler = RoutingReconciler::new(
        storage,
        route_state,
        proxy.clone() as Arc<dyn ProxyPort>,
        ReconcileConfig {
            interval: Duration::from_millis(250),
            max_backoff: Duration::from_millis(500),
        },
    );
    let wake = reconciler.wake_handle();
    let cancel = CancellationToken::new();
    let runner = tokio::spawn(reconciler.run(cancel.clone()));

    // Trigger one failed reconcile deterministically; it must enter a
    // 500ms retry floor before another apply is attempted.
    wake.notify_one();
    tokio::time::timeout(Duration::from_millis(300), async {
        while proxy.applies.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("initial wake must trigger one reconcile attempt");
    assert_eq!(proxy.applies.load(Ordering::SeqCst), 1);

    // Repeated route events during the failed-tick backoff must be consumed,
    // not interpreted as permission to hammer the broken proxy.
    for _ in 0..12 {
        wake.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(proxy.applies.load(Ordering::SeqCst), 1, "backoff floor must survive event wakes");

    cancel.cancel();
    runner.await.expect("reconciler task joins").expect("reconciler shuts down cleanly");
}
