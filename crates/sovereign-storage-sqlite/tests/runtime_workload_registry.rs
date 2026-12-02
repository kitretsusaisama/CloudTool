use sovereign_storage_sqlite::{SqliteState, workload_registry::{DesiredWorkloadState, NewRuntimeWorkload, ObservedWorkloadState}};
use uuid::Uuid;
use sha2::{Digest, Sha256};

fn new_workload() -> NewRuntimeWorkload {
    let id = Uuid::new_v4();
    let spec_json = r#"{"schema_version":"v1"}"#.to_string();
    let digest = Sha256::digest(spec_json.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    NewRuntimeWorkload {
        workload_id: id, tenant_id: Uuid::new_v4(), app_id: Uuid::new_v4(), deployment_id: Uuid::new_v4(),
        host_id: None, desired_state: DesiredWorkloadState::Running,
        spec_json, spec_sha256: digest,
        cgroup_name: format!("workload-{}", id.simple()),
    }
}

#[tokio::test]
async fn durable_workload_is_created_before_runtime_observation() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let input = new_workload();
    let record = db.create_runtime_workload(input.clone()).await.unwrap();
    assert_eq!(record.workload_id, input.workload_id);
    assert_eq!(record.desired_state, DesiredWorkloadState::Running);
    assert_eq!(record.observed_state, ObservedWorkloadState::Unknown);
    assert_eq!(record.generation, 1);
    assert_eq!(record.fencing_token, 0);
}

#[tokio::test]
async fn lease_is_exclusive_and_expiry_mints_a_new_fence() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let record = db.create_runtime_workload(new_workload()).await.unwrap();
    let first = db.claim_runtime_workload(record.workload_id, "node-a", 100, 30).await.unwrap().unwrap();
    assert_eq!(first.fencing_token, 1);
    assert!(db.claim_runtime_workload(record.workload_id, "node-b", 110, 30).await.unwrap().is_none());
    let second = db.claim_runtime_workload(record.workload_id, "node-b", 131, 30).await.unwrap().unwrap();
    assert_eq!(second.fencing_token, 2);
    assert!(!db.set_runtime_observed_state(record.workload_id, "node-a", first.fencing_token, ObservedWorkloadState::Creating, None, None, None, 132).await.unwrap());
    assert!(db.set_runtime_observed_state(record.workload_id, "node-b", second.fencing_token, ObservedWorkloadState::Creating, None, None, None, 132).await.unwrap());
    assert!(!db.release_runtime_lease(record.workload_id, "node-a", first.fencing_token, 133).await.unwrap());
    assert!(db.release_runtime_lease(record.workload_id, "node-b", second.fencing_token, 133).await.unwrap());
}

#[tokio::test]
async fn invalid_identity_spec_hash_and_cgroup_name_are_rejected() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let mut input = new_workload(); input.spec_sha256 = "not-a-digest".into();
    assert!(db.create_runtime_workload(input).await.is_err());
    let mut input = new_workload(); input.cgroup_name = "../../host".into();
    assert!(db.create_runtime_workload(input).await.is_err());
    let mut input = new_workload(); input.workload_id = Uuid::nil();
    assert!(db.create_runtime_workload(input).await.is_err());
}

#[tokio::test]
async fn desired_state_updates_are_generation_cas_and_digest_verified() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let input = new_workload();
    let record = db.create_runtime_workload(input.clone()).await.unwrap();
    let spec = r#"{"schema_version":"v1","revision":2}"#;
    let digest = Sha256::digest(spec.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(db.set_runtime_desired_state(record.workload_id, 1, DesiredWorkloadState::Stopped, spec, &digest, 200).await.unwrap(), Some(2));
    assert_eq!(db.set_runtime_desired_state(record.workload_id, 1, DesiredWorkloadState::Running, &input.spec_json, &input.spec_sha256, 201).await.unwrap(), None);
    let updated = db.get_runtime_workload(record.workload_id).await.unwrap().unwrap();
    assert_eq!(updated.generation, 2);
    assert_eq!(updated.desired_state, DesiredWorkloadState::Stopped);
    assert_eq!(updated.fencing_token, 1, "new intent fences any prior reconciler");
    assert!(db.set_runtime_desired_state(record.workload_id, 2, DesiredWorkloadState::Running, spec, &"0".repeat(64), 202).await.is_err());
}

#[tokio::test]
async fn reconciliation_scan_is_bounded_and_excludes_currently_leased_rows() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let record = db.create_runtime_workload(new_workload()).await.unwrap();
    assert_eq!(db.list_runtime_workloads_due(100, 10).await.unwrap().len(), 1);
    let lease = db.claim_runtime_workload(record.workload_id, "node-a", 100, 30).await.unwrap().unwrap();
    assert!(db.list_runtime_workloads_due(101, 10).await.unwrap().is_empty());
    assert!(db.list_runtime_workloads_due(101, 0).await.is_err());
    assert!(db.release_runtime_lease(record.workload_id, "node-a", lease.fencing_token, 102).await.unwrap());
    assert_eq!(db.list_runtime_workloads_due(103, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn create_is_idempotent_only_for_identical_immutable_input() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let input = new_workload();
    let first = db.create_runtime_workload(input.clone()).await.unwrap();
    let second = db.create_runtime_workload(input.clone()).await.unwrap();
    assert_eq!(first, second);
    let mut conflicting = input;
    conflicting.desired_state = DesiredWorkloadState::Stopped;
    assert!(db.create_runtime_workload(conflicting).await.is_err());
}


#[tokio::test]
async fn running_observation_cannot_be_forged_without_process_identity() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let record = db.create_runtime_workload(new_workload()).await.unwrap();
    let lease = db.claim_runtime_workload(record.workload_id, "node-a", 100, 30).await.unwrap().unwrap();
    assert!(db.set_runtime_observed_state(record.workload_id, "node-a", lease.fencing_token, ObservedWorkloadState::Running, None, None, None, 101).await.is_err());
}

#[tokio::test]
async fn restart_deadline_excludes_workload_until_due() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let record = db.create_runtime_workload(new_workload()).await.unwrap();
    let lease = db.claim_runtime_workload(record.workload_id, "node-a", 100, 30).await.unwrap().unwrap();
    assert!(db.schedule_runtime_restart(record.workload_id, "node-a", lease.fencing_token, 101, 60, "process_exit").await.unwrap());
    assert!(db.list_runtime_workloads_due(120, 10).await.unwrap().is_empty());
    assert_eq!(db.list_runtime_workloads_due(161, 10).await.unwrap().len(), 1);
}
