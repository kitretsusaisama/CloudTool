//! Certificate inventory tests (V0.6 hosting blueprint §4.3): the
//! SQLite adapter is the single chokepoint that enforces the
//! lifecycle FSM, the one-serving-certificate-per-hostname-set rule
//! (invariant 4), monotonic delivery generations (invariant 5), and
//! durable operation checkpoints (invariant 1).
//!
//! These are behavioral tests over the real tables, not schema
//! snapshots: every assertion is about what the *port* does with a
//! write, because that is the layer the reconciler and CLI will call.

use sovereign_core::domain::{
    AuditQuery, CertificateId, CertificateStatus, ChallengeMethod, NewCertificate, NewServer,
    ServerId, ServerRole,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    CertificateEvent, CertificateMaterial, CertificateStorePort, OperationStatus, StoragePort,
};
use sovereign_storage_sqlite::SqliteState;

async fn fresh() -> SqliteState {
    SqliteState::open_in_memory_named(&format!("cert-store-{}", uuid::Uuid::new_v4()))
        .await
        .expect("open mem")
}

async fn add_server(s: &SqliteState, hostname: &str) -> ServerId {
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
    .id
}

fn new_cert(server_id: ServerId, hosts: &[&str]) -> NewCertificate {
    NewCertificate {
        server_id,
        hostnames: hosts.iter().map(|h| h.to_string()).collect(),
        issuer: "letsencrypt".into(),
        issuer_kind: sovereign_core::domain::IssuerKind::Acme,
        challenge: ChallengeMethod::Dns01,
        acme_account_ref: Some("acme://ietf/acme/directory#kid-1".into()),
        dns_provider_ref: Some("dnsprovider:he-con-1".into()),
        deployment_target: Some("proxy:edge-1".into()),
    }
}

fn to_event(to: CertificateStatus, actor: &str) -> CertificateEvent {
    CertificateEvent {
        to,
        error: None,
        retry_after: None,
        actor: actor.into(),
    }
}

/// Apply a legal chain of transitions, failing loudly on the first
/// refused edge (with the state we were coming from).
async fn walk(s: &SqliteState, id: CertificateId, chain: &[CertificateStatus]) {
    let mut from = s.get_certificate(id).await.unwrap().unwrap().status;
    for &to in chain {
        match s.transition_certificate(id, to_event(to, "test")).await {
            Ok(c) => from = c.status,
            Err(e) => panic!("walk: edge {from} -> {to} refused: {e}"),
        }
    }
}

#[tokio::test]
async fn happy_path_persists_and_audits_every_edge() {
    let s = fresh().await;
    let server = add_server(&s, "edge-1.example.com").await;

    let cert = s
        .add_certificate(new_cert(server, &["app.example.com"]), "cli:alice")
        .await
        .expect("add certificate");
    assert_eq!(cert.status, CertificateStatus::Pending);
    assert_eq!(cert.generation, 0);
    assert_eq!(cert.hostnames, vec!["app.example.com".to_string()]);

    walk(
        &s,
        cert.id,
        &[
            CertificateStatus::Issuing,
            CertificateStatus::Issued,
            CertificateStatus::Deploying,
            CertificateStatus::Active,
        ],
    )
    .await;

    let audits = s
        .query_audit(AuditQuery {
            target: Some(format!("certificate:{}", cert.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    // add + four transitions, all under the `domain` kind.
    assert_eq!(audits.len(), 5);
    let last_edge = audits
        .iter()
        .find(|a| a.payload.get("to").map(|v| v.as_str()) == Some(Some("active")))
        .expect("the ->active edge is audited");
    assert_eq!(last_edge.payload["from"], "deploying");
    assert_eq!(last_edge.actor, "test");

    let after = s.get_certificate(cert.id).await.unwrap().unwrap();
    assert_eq!(after.status, CertificateStatus::Active);
    // The actor column tracks the lifecycle writer, not the opener.
    assert_eq!(after.actor, "test");
}

#[tokio::test]
async fn illegal_transitions_are_refused_and_change_nothing() {
    let s = fresh().await;
    let server = add_server(&s, "edge-2.example.com").await;
    let cert = s
        .add_certificate(new_cert(server, &["www.example.com"]), "cli")
        .await
        .unwrap();

    // Pending -> Active is the "records success without serving it"
    // bug the FSM exists to prevent.
    let err = s
        .transition_certificate(cert.id, to_event(CertificateStatus::Active, "cli"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AppError::InvalidTransition(_, from, to) if from == "pending" && to == "active"),
        "got {err:?}"
    );

    let after = s.get_certificate(cert.id).await.unwrap().unwrap();
    assert_eq!(after.status, CertificateStatus::Pending);

    // A refused transition leaves no audit trail.
    let audits = s
        .query_audit(AuditQuery {
            target: Some(format!("certificate:{}", cert.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(audits.len(), 1); // CERT_ADD only

    // Unknown id is an honest NotFound.
    let missing = CertificateId::generate();
    let err = s
        .transition_certificate(missing, to_event(CertificateStatus::Issuing, "cli"))
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::NotFound("certificate")), "got {err:?}");
}

#[tokio::test]
async fn failed_issuance_records_retry_schedule() {
    let s = fresh().await;
    let server = add_server(&s, "edge-3.example.com").await;
    let cert = s
        .add_certificate(new_cert(server, &["retry.example.com"]), "cli")
        .await
        .unwrap();

    s.transition_certificate(cert.id, to_event(CertificateStatus::Issuing, "renewer"))
        .await
        .unwrap();
    let back = s
        .transition_certificate(
            cert.id,
            CertificateEvent {
                to: CertificateStatus::Pending,
                error: Some("dns-01 propagation timed out".into()),
                retry_after: Some(1_800_000_060),
                actor: "renewer".into(),
            },
        )
        .await
        .unwrap();

    // `retry_after` is kept on the Pending retry path so the schedule
    // survives a crash; `failure_reason` belongs to failure *states*,
    // so it is cleared on the way back to Pending.
    assert_eq!(back.status, CertificateStatus::Pending);
    assert_eq!(back.retry_after, Some(1_800_000_060));
    assert_eq!(back.failure_reason, None);

    // Re-entry clears the old schedule.
    let fwd = s
        .transition_certificate(cert.id, to_event(CertificateStatus::Issuing, "renewer"))
        .await
        .unwrap();
    assert_eq!(fwd.retry_after, None);
}

#[tokio::test]
async fn hostname_set_collides_per_server_not_globally() {
    let s = fresh().await;
    let a = add_server(&s, "edge-a.example.com").await;
    let b = add_server(&s, "edge-b.example.com").await;

    // Same set, different servers: allowed (invariant 4 scopes per
    // serving server).
    s.add_certificate(new_cert(a, &["shop.example.com"]), "cli")
        .await
        .unwrap();
    s.add_certificate(new_cert(b, &["shop.example.com"]), "cli")
        .await
        .unwrap();

    // Same set, same server, different *spelling order*: collides,
    // because the canonical key is sorted.
    s.add_certificate(
        new_cert(a, &["admin.shop.example.com", "shop.example.com"]),
        "cli",
    )
    .await
    .unwrap();
    let again = s
        .add_certificate(
            new_cert(a, &["shop.example.com", "admin.shop.example.com"]),
            "cli",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(again, AppError::Validation(ref m) if m.contains("non-revoked certificate")),
        "got {again:?}"
    );
}

#[tokio::test]
async fn delivery_generations_are_monotonic() {
    let s = fresh().await;
    let server = add_server(&s, "edge-4.example.com").await;
    let cert = s
        .add_certificate(new_cert(server, &["mono.example.com"]), "cli")
        .await
        .unwrap();
    walk(
        &s,
        cert.id,
        &[
            CertificateStatus::Issuing,
            CertificateStatus::Issued,
            CertificateStatus::Deploying,
        ],
    )
    .await;

    let fingerprint = "aa".repeat(32);
    s.set_certificate_material(
        cert.id,
        &CertificateMaterial::new(fingerprint.clone(), 1_800_000_000, 1_807_000_000),
        "acme",
    )
    .await
    .unwrap();

    let delivered = s
        .record_certificate_delivery(cert.id, 7, 1_800_000_100, "renewer")
        .await
        .unwrap();
    assert_eq!(delivered.generation, 7);
    assert_eq!(delivered.last_successful_reload, Some(1_800_000_100));

    // The delivery is only *asserted* by the `Deploying -> Active`
    // edge, taken after the generation is recorded (§4.3: Active
    // means verified-served).
    s.transition_certificate(cert.id, to_event(CertificateStatus::Active, "test"))
        .await
        .unwrap();

    // A late-arriving report for an older generation must not rewind
    // the inventory (stale worker / retried fan-out).
    let err = s
        .record_certificate_delivery(cert.id, 6, 1_800_000_200, "renewer")
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    let after = s.get_certificate(cert.id).await.unwrap().unwrap();
    assert_eq!(after.generation, 7);

    // Equal generations are stale too (double report).
    assert!(s
        .record_certificate_delivery(cert.id, 7, 1_800_000_300, "renewer")
        .await
        .is_err());

    // Material metadata round-trips; nothing secret is stored.
    assert_eq!(after.fingerprint_sha256.as_deref(), Some(fingerprint.as_str()));
    assert_eq!(after.not_after, Some(1_807_000_000));
}

#[tokio::test]
async fn operation_checkpoints_open_and_close() {
    let s = fresh().await;
    let server = add_server(&s, "edge-5.example.com").await;
    let cert = s
        .add_certificate(new_cert(server, &["ops.example.com"]), "cli")
        .await
        .unwrap();

    let op = s
        .begin_certificate_operation(cert.id, "issue")
        .await
        .expect("open issue op");
    // Only terminal closes are accepted — an open op must stay visible
    // to the reconciler's crash sweep.
    assert!(s
        .finish_certificate_operation(op, OperationStatus::Running, None)
        .await
        .is_err());
    s.finish_certificate_operation(op, OperationStatus::Succeeded, None)
        .await
        .unwrap();
    // Closing twice is NotFound, not a silent success.
    assert!(s
        .finish_certificate_operation(op, OperationStatus::Failed, Some("dup"))
        .await
        .is_err());

    // Unknown kinds never reach the table.
    assert!(s
        .begin_certificate_operation(cert.id, "purge")
        .await
        .is_err());

    // Failed closes carry the reason.
    let op2 = s.begin_certificate_operation(cert.id, "deploy").await.unwrap();
    s.finish_certificate_operation(op2, OperationStatus::Failed, Some("nginx -t failed"))
        .await
        .unwrap();
}

#[tokio::test]
async fn list_scopes_by_server() {
    let s = fresh().await;
    let a = add_server(&s, "list-a.example.com").await;
    let b = add_server(&s, "list-b.example.com").await;
    s.add_certificate(new_cert(a, &["x.example.com"]), "cli")
        .await
        .unwrap();
    s.add_certificate(new_cert(a, &["y.example.com"]), "cli")
        .await
        .unwrap();
    s.add_certificate(new_cert(b, &["z.example.com"]), "cli")
        .await
        .unwrap();

    assert_eq!(s.list_certificates(None).await.unwrap().len(), 3);
    assert_eq!(s.list_certificates(Some(a)).await.unwrap().len(), 2);
    assert_eq!(s.list_certificates(Some(b)).await.unwrap().len(), 1);
}

#[tokio::test]
async fn set_certificate_material_rejects_mismatched_key_and_expired() {
    let s = fresh().await;
    let srv = add_server(&s, "edge-validation").await;
    let cert = s
        .add_certificate(new_cert(srv, &["valid.example.com"]), "tester")
        .await
        .unwrap();

    // Mismatched key rejected
    let mut bad_key = CertificateMaterial::new("aa".repeat(32), 1_800_000_000, 1_900_000_000);
    bad_key.key_matches = false;
    let err = s.set_certificate_material(cert.id, &bad_key, "acme").await.unwrap_err();
    assert!(matches!(err, sovereign_core::error::AppError::Validation(_)));

    // Expired material (not_after <= now) rejected
    let expired = CertificateMaterial::new("aa".repeat(32), 1_000_000_000, 1_100_000_000);
    let err = s.set_certificate_material(cert.id, &expired, "acme").await.unwrap_err();
    assert!(matches!(err, sovereign_core::error::AppError::Validation(_)));
}
