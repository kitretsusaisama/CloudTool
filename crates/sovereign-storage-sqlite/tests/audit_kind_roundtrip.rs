//! Every persisted audit kind must survive SQLite readback without being
//! collapsed into the generic `system` category. This protects both
//! `sovereign audit list` and immutable-ID JSONL exports.

use sovereign_core::domain::{AuditEvent, AuditKind, AuditQuery, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

#[tokio::test]
async fn all_audit_kinds_round_trip_through_sqlite_and_id_pagination() {
    let state = SqliteState::open_in_memory_named("audit-kind-roundtrip")
        .await
        .expect("open SQLite");

    let expected = vec![
        AuditKind::AppLifecycle,
        AuditKind::Deploy,
        AuditKind::Rollback,
        AuditKind::SecretChange,
        AuditKind::Backup,
        AuditKind::Domain,
        AuditKind::Server,
        AuditKind::User,
        AuditKind::System,
        AuditKind::Webhook,
        AuditKind::Job,
        AuditKind::Exec,
    ];

    for (index, kind) in expected.iter().cloned().enumerate() {
        state
            .append_audit(AuditEvent {
                id: None,
                ts: Timestamp(1_730_000_000 + index as i64),
                actor: "system:p20-audit-kind-test".to_string(),
                kind,
                target: Some(format!("audit-kind:{index}")),
                payload: serde_json::json!({ "ordinal": index }),
                policy_decision: None,
            })
            .await
            .expect("append audit event");
    }

    // The normal reader is newest-first; compare by target to keep the
    // assertion explicit and independent of the storage sort direction.
    let mut listed = state
        .query_audit(AuditQuery {
            actor: Some("system:p20-audit-kind-test".to_string()),
            limit: 100,
            ..AuditQuery::default()
        })
        .await
        .expect("query audit events");
    listed.sort_by_key(|event| {
        event
            .target
            .as_deref()
            .and_then(|target| target.strip_prefix("audit-kind:"))
            .and_then(|ordinal| ordinal.parse::<usize>().ok())
            .expect("test target ordinal")
    });
    assert_eq!(listed.len(), expected.len());
    for (event, expected_kind) in listed.iter().zip(expected.iter()) {
        assert_eq!(&event.kind, expected_kind, "audit kind for {:?}", event.target);
    }

    // The exact reader used by export is ascending and bounded by an
    // immutable upper row ID. It must preserve the same kind values.
    let through_id = listed
        .iter()
        .filter_map(|event| event.id)
        .max()
        .expect("persisted audit rows have immutable IDs");
    let pages = state
        .query_audit_page(
            AuditQuery {
                actor: Some("system:p20-audit-kind-test".to_string()),
                limit: 100,
                ..AuditQuery::default()
            },
            0,
            through_id,
        )
        .await
        .expect("query audit export page");
    assert_eq!(pages.len(), expected.len());
    for (event, expected_kind) in pages.iter().zip(expected.iter()) {
        assert_eq!(&event.kind, expected_kind);
    }
}
