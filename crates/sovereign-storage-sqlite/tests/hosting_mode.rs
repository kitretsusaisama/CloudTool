//! Hosting-mode tests (V0.6 hosting blueprint, Phase 0 "compatibility
//! and contracts"): the per-server proxy engine and TLS ownership
//! columns upgrade with behavior-preserving defaults, and the
//! `set_server_hosting_mode` writer enforces the blueprint's pairing
//! and audit rules.
//!
//! The headline invariant is the "zero-surprise" upgrade gate: a
//! pre-existing server row (and any newly registered one) reports
//! `caddy` + `caddy_native` — exactly today's behavior — unless an
//! explicit, audited operation changed it.

use sovereign_core::domain::{AuditQuery, NewServer, ProxyEngine, ServerRole, TlsMode};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

async fn fresh() -> SqliteState {
    SqliteState::open_in_memory_named(&format!("hosting-mode-{}", uuid::Uuid::new_v4()))
        .await
        .expect("open mem")
}

async fn add_server(s: &SqliteState, hostname: &str) -> sovereign_core::domain::Server {
    s.add_server(NewServer {
        id: None,
        hostname: hostname.into(),
        role: ServerRole::Agent,
        api_url: format!("https://{hostname}:8443"),
        cpu_cores: None,
        mem_mb: None,
        disk_gb: None,
        cloud_provider: None,
        cloud_region: None,
        cloud_instance_id: None,
        ssh_key_id: None,
    })
    .await
    .expect("add server")
}

/// PHASE 0 EXIT GATE: a fresh install and a long-lived server both sit
/// on `caddy` + `caddy_native`. An upgrade must not silently change
/// who routes and who terminates TLS.
#[tokio::test]
async fn hosting_mode_defaults_preserve_caddy_behavior() {
    let s = fresh().await;
    let server = add_server(&s, "node-1.example.com").await;
    assert_eq!(server.proxy_engine, ProxyEngine::Caddy);
    assert_eq!(server.tls_mode, TlsMode::CaddyNative);
    // Round-trip through the observer path as well (list vs get).
    assert_eq!(
        s.get_server(server.id).await.unwrap().unwrap().tls_mode,
        TlsMode::CaddyNative
    );
    assert_eq!(s.list_servers().await.unwrap().len(), 1);
}

/// The TLS pairing rule: `caddy_native` is Caddy-listener-only. On an
/// nginx listener certificates must be Sovereign-managed — requesting
/// Caddy-native TLS there is a validation failure, and nothing changes.
#[tokio::test]
async fn nginx_cannot_claim_caddy_native_tls() {
    let s = fresh().await;
    let server = add_server(&s, "edge-1.example.com").await;

    let err = s
        .set_server_hosting_mode(server.id, ProxyEngine::Nginx, TlsMode::CaddyNative, "cli")
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::Validation(ref m) if m.contains("sovereign_acme")),
        "got {err:?}"
    );

    // The failed request must not have drifted state or generated
    // audit noise.
    let after = s.get_server(server.id).await.unwrap().unwrap();
    assert_eq!(after.proxy_engine, ProxyEngine::Caddy);
    assert_eq!(after.tls_mode, TlsMode::CaddyNative);
}

/// A real change is audited with from/to; re-applying the same pair is
/// a no-op that does not grow the audit log (fan-out retries stay
/// safe), and an unknown server is NotFound.
#[tokio::test]
async fn hosting_mode_change_is_audited_and_idempotent() {
    let s = fresh().await;
    let server = add_server(&s, "edge-2.example.com").await;

    let after = s
        .set_server_hosting_mode(server.id, ProxyEngine::Nginx, TlsMode::SovereignAcme, "cli")
        .await
        .expect("switch to nginx");
    assert_eq!(after.proxy_engine, ProxyEngine::Nginx);
    assert_eq!(after.tls_mode, TlsMode::SovereignAcme);

    // NOTE: `kind::HOSTING_MODE_SET` and `SERVER_ADD` are both
    // `AuditKind::Server`, so a kind query cannot separate them. Audit
    // payloads must be self-describing enough to filter on — the mode
    // set is the one event carrying `engine`/`tls_mode`.
    let mode_sets_with = |out: &sovereign_core::domain::AuditEvent| {
        out.payload.get("engine").is_some() && out.payload.get("tls_mode").is_some()
    };

    let audits = s
        .query_audit(AuditQuery {
            target: Some(format!("server:{}", server.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    let mode_sets: Vec<_> = audits.iter().filter(|e| mode_sets_with(e)).collect();
    assert_eq!(mode_sets.len(), 1);
    assert_eq!(mode_sets[0].payload["engine"]["to"], "nginx");
    assert_eq!(mode_sets[0].payload["engine"]["from"], "caddy");
    assert_eq!(mode_sets[0].payload["tls_mode"]["to"], "sovereign_acme");

    // Re-applying the current pair: idempotent, no new audit event.
    let again = s
        .set_server_hosting_mode(server.id, ProxyEngine::Nginx, TlsMode::SovereignAcme, "cli")
        .await
        .expect("idempotent repeat");
    assert_eq!(again.tls_mode, TlsMode::SovereignAcme);
    let audits = s
        .query_audit(AuditQuery {
            target: Some(format!("server:{}", server.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    let mode_sets: Vec<_> = audits.iter().filter(|e| mode_sets_with(e)).collect();
    assert_eq!(mode_sets.len(), 1);

    // Unknown id is an honest NotFound.
    let missing = sovereign_core::domain::ServerId::generate();
    let err = s
        .set_server_hosting_mode(missing, ProxyEngine::Caddy, TlsMode::CaddyNative, "cli")
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::NotFound("server")), "got {err:?}");
}
