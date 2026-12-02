use std::collections::{BTreeMap, BTreeSet};
use sovereign_runtime_api::{
    FilesystemSpec, ImagePin, IsolationClass, IsolationRequirements, NetworkMode, NetworkSpec,
    ProcessSpec, ResourceLimits, RestartPolicy, WorkloadSpec,
};
use sovereign_storage_sqlite::{
    SqliteState,
    host_registry::{RuntimeHostRegistration, RuntimeHostStatus},
    workload_registry::{DesiredWorkloadState, NewRuntimeWorkload},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const BOOT_A: &str = "00000000-0000-4000-8000-000000000001";
const BOOT_B: &str = "00000000-0000-4000-8000-000000000002";

fn digest(data: &str) -> String { Sha256::digest(data.as_bytes()).iter().map(|b| format!("{b:02x}")).collect() }

fn spec() -> WorkloadSpec {
    let id = Uuid::new_v4();
    let tenant = Uuid::new_v4();
    let app = Uuid::new_v4();
    let deployment = Uuid::new_v4();
    let manifest = format!("sha256:{}", "a".repeat(64));
    WorkloadSpec {
        schema_version: "v1".into(), workload_id: id, tenant_id: tenant, app_id: app, deployment_id: deployment,
        image: ImagePin { reference: format!("registry.example/app@{manifest}"), manifest_digest: manifest, os: "linux".into(), architecture: "amd64".into() },
        process: ProcessSpec { entrypoint: vec!["/app".into()], args: vec![], working_directory: None, uid: 1000, gid: 1000 },
        environment: vec![], resources: ResourceLimits::default(),
        isolation: IsolationRequirements { class: IsolationClass::HostKernelNamespace, require_user_namespace: true, no_new_privileges: true, require_seccomp: true, read_only_rootfs: true, permitted_capabilities: vec![] },
        filesystem: FilesystemSpec { read_only_rootfs: true, mounts: vec![], private_tmp: true },
        network: NetworkSpec { mode: NetworkMode::Isolated, egress_allow: vec![], published_ports: vec![] },
        restart: RestartPolicy::Always,
    }
}

fn host(id: Uuid, boot_id: &str, memory: i64, pids: i64) -> RuntimeHostRegistration {
    RuntimeHostRegistration {
        host_id: id, node_identity: "a".repeat(64), boot_id: boot_id.into(), architecture: "amd64".into(), agent_version: "0.1.0".into(),
        cpu_capacity_millis: 2000, memory_capacity_bytes: memory, pids_capacity: pids,
        controllers: ["cpu", "memory", "pids"].into_iter().map(str::to_owned).collect::<BTreeSet<_>>(),
        capabilities: ["cgroup_v2", "clone3_into_cgroup", "pidfd", "userns", "seccomp", "cgroup_kill", "cgroup_freeze", "overlayfs"].into_iter().map(str::to_owned).collect(),
        isolation_classes: ["host_kernel_namespace"].into_iter().map(str::to_owned).collect(),
        labels: BTreeMap::from([("zone".into(), "test".into())]),
    }
}

async fn create_workload(db: &SqliteState) -> (Uuid, WorkloadSpec) {
    let spec = spec();
    let json = serde_json::to_string(&spec).unwrap();
    let record = db.create_runtime_workload(NewRuntimeWorkload {
        workload_id: spec.workload_id, tenant_id: spec.tenant_id, app_id: spec.app_id, deployment_id: spec.deployment_id,
        host_id: None, desired_state: DesiredWorkloadState::Running, spec_json: json.clone(), spec_sha256: digest(&json),
        cgroup_name: format!("workload-{}", spec.workload_id.simple()),
    }).await.unwrap();
    (record.workload_id, spec)
}

#[tokio::test]
async fn admission_reserves_resources_atomically_and_refuses_overcommit() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    db.register_runtime_host(host(host_id, BOOT_A, 600 * 1024 * 1024, 300), 100).await.unwrap();
    let (first, _) = create_workload(&db).await;
    let (second, _) = create_workload(&db).await;
    let assigned = db.admit_runtime_workload(first, 1, host_id, 101, 30).await.unwrap().unwrap();
    assert_eq!(assigned.cpu_millis, 1000);
    assert_eq!(assigned.memory_bytes, 512 * 1024 * 1024);
    assert_eq!(assigned.pids_count, 256);
    assert!(db.admit_runtime_workload(second, 1, host_id, 102, 30).await.unwrap().is_none());
    assert_eq!(db.get_runtime_workload_assignment(first).await.unwrap().unwrap(), assigned);
}

#[tokio::test]
async fn launch_permit_requires_current_lease_and_host_assignment() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let enrolled = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().is_some());
    let lease = db.claim_runtime_workload(workload_id, "worker-1", 102, 30).await.unwrap().unwrap();
    let attempt = Uuid::new_v4();
    let permit = db.prepare_runtime_launch(workload_id, "worker-1", lease.fencing_token, attempt, host_id, enrolled.host_generation, 103, 30).await.unwrap().unwrap();
    assert_eq!(permit.workload_generation, 1);
    assert_eq!(permit.host_generation, enrolled.host_generation);
    assert_eq!(permit.host_boot_id, BOOT_A);
    assert!(db.prepare_runtime_launch(workload_id, "worker-2", lease.fencing_token, Uuid::new_v4(), host_id, enrolled.host_generation, 104, 30).await.unwrap().is_none());
    assert!(db.prepare_runtime_launch(workload_id, "worker-1", lease.fencing_token, Uuid::new_v4(), host_id, enrolled.host_generation, 105, 30).await.unwrap().is_none(), "same lease cannot mint a different attempt ID");
}

#[tokio::test]
async fn admission_rejects_missing_backend_capability_and_unreleased_host_migration() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_a = Uuid::new_v4();
    let host_b = Uuid::new_v4();
    db.register_runtime_host(host(host_a, BOOT_A, 4 * 1024 * 1024 * 1024, 4096), 100).await.unwrap();
    let mut restricted = host(host_b, BOOT_A, 4 * 1024 * 1024 * 1024, 4096);
    restricted.node_identity = "b".repeat(64);
    restricted.capabilities.remove("seccomp");
    db.register_runtime_host(restricted, 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    assert!(db.admit_runtime_workload(workload_id, 1, host_b, 101, 30).await.unwrap().is_none());
    assert!(db.admit_runtime_workload(workload_id, 1, host_a, 102, 30).await.unwrap().is_some());
    // A second host cannot take the assignment while the old host still owns it.
    let mut second = host(Uuid::new_v4(), BOOT_A, 4 * 1024 * 1024 * 1024, 4096);
    second.node_identity = "c".repeat(64);
    let host_c = second.host_id;
    db.register_runtime_host(second, 103).await.unwrap();
    assert!(db.admit_runtime_workload(workload_id, 1, host_c, 104, 30).await.unwrap().is_none());
}

#[tokio::test]
async fn host_boot_change_fences_old_heartbeats_and_process_writes() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let enrolled = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let next = db.register_runtime_host(host(host_id, BOOT_B, 2 * 1024 * 1024 * 1024, 2048), 200).await.unwrap();
    assert_eq!(next.host_generation, enrolled.host_generation + 1);
    assert!(!db.heartbeat_runtime_host(host_id, &"a".repeat(64), BOOT_A, enrolled.host_generation, 201).await.unwrap());
    assert!(db.heartbeat_runtime_host(host_id, &"a".repeat(64), BOOT_B, next.host_generation, 202).await.unwrap());
}

#[tokio::test]
async fn draining_and_stale_hosts_are_not_admitted() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let record = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    assert!(db.set_runtime_host_status(host_id, record.host_generation, RuntimeHostStatus::Draining, 101).await.unwrap());
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 102, 30).await.unwrap().is_none());
    assert!(db.set_runtime_host_status(host_id, record.host_generation, RuntimeHostStatus::Active, 103).await.unwrap());
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 200, 30).await.unwrap().is_none());
}

#[tokio::test]
async fn stopped_intent_retains_assignment_until_stop_is_fenced_and_empty() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let host_record = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, spec) = create_workload(&db).await;
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().is_some());
    let json = serde_json::to_string(&spec).unwrap();
    let digest = digest(&json);
    assert_eq!(db.set_runtime_desired_state(workload_id, 1, DesiredWorkloadState::Stopped, &json, &digest, 102).await.unwrap(), Some(2));
    let lease = db.claim_runtime_workload(workload_id, "worker-stop", 103, 30).await.unwrap().unwrap();
    let permit = db.prepare_runtime_stop(workload_id, "worker-stop", lease.fencing_token, host_id, host_record.host_generation, 104, 30).await.unwrap().unwrap();
    assert_eq!(permit.workload_generation, 2);
    assert_eq!(permit.host_boot_id, BOOT_A);
    assert!(db.clear_runtime_process_identity(workload_id, "worker-stop", lease.fencing_token, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Stopped, None, None, 105).await.unwrap());
    assert!(db.release_runtime_workload_assignment(workload_id, host_id, 106).await.unwrap());
    let final_record = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert_eq!(final_record.host_id, None);
    assert_eq!(final_record.observed_state, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Stopped);
}

#[tokio::test]
async fn boot_recovery_clears_only_identity_from_previous_host_boot() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().unwrap();
    let lease = db.claim_runtime_workload(workload_id, "node-a", 102, 30).await.unwrap().unwrap();
    let attempt_id = Uuid::new_v4();
    let permit = db.prepare_runtime_launch(workload_id, "node-a", lease.fencing_token, attempt_id, host_id, 1, 103, 30).await.unwrap().unwrap();
    assert_eq!(permit.attempt_id, attempt_id);
    let replay = db.prepare_runtime_launch(workload_id, "node-a", lease.fencing_token, attempt_id, host_id, 1, 104, 30).await.unwrap().unwrap();
    assert_eq!(replay.attempt_id, attempt_id, "same launch attempt must be idempotent under the same fence");
    assert!(db.record_runtime_process_identity(workload_id, "node-a", lease.fencing_token, attempt_id, host_id, 1, 1234, 98765, BOOT_A, 4026532000, 105).await.unwrap());
    db.register_runtime_host(host(host_id, BOOT_B, 2 * 1024 * 1024 * 1024, 2048), 200).await.unwrap();
    let next_lease = db.claim_runtime_workload(workload_id, "node-a", 201, 30).await.unwrap().unwrap();
    assert!(db.clear_identity_after_host_reboot(workload_id, "node-a", next_lease.fencing_token, host_id, BOOT_B, 2, 202).await.unwrap());
    let cleared = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert!(cleared.runtime_pid.is_none());
    assert!(cleared.runtime_start_time.is_none());
    assert_eq!(cleared.observed_state, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Orphaned);
    // The new boot incarnation must be re-admitted before it can receive a
    // fresh launch permit; the stale assignment generation is not reusable.
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 203, 30).await.unwrap().is_some());
    let relaunched_lease = db.claim_runtime_workload(workload_id, "node-a", 204, 30).await.unwrap().unwrap();
    let next_attempt = Uuid::new_v4();
    let next_permit = db.prepare_runtime_launch(workload_id, "node-a", relaunched_lease.fencing_token, next_attempt, host_id, 2, 205, 30).await.unwrap().unwrap();
    assert_eq!(next_permit.host_boot_id, BOOT_B);
}

#[tokio::test]
async fn interrupted_launch_can_only_be_aborted_after_agent_proves_empty_cgroup() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let enrolled = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().unwrap();
    let lease = db.claim_runtime_workload(workload_id, "worker-crash", 102, 30).await.unwrap().unwrap();
    let attempt = Uuid::new_v4();
    db.prepare_runtime_launch(workload_id, "worker-crash", lease.fencing_token, attempt, host_id, enrolled.host_generation, 103, 30).await.unwrap().unwrap();
    assert!(db.abort_runtime_launch_attempt(workload_id, "worker-crash", lease.fencing_token, attempt, 1, host_id, enrolled.host_generation, BOOT_A, 104, 5, "launch_interrupted", false).await.is_err());
    assert!(db.abort_runtime_launch_attempt(workload_id, "worker-crash", lease.fencing_token, attempt, 1, host_id, enrolled.host_generation, BOOT_A, 104, 5, "launch_interrupted", true).await.unwrap());
    let record = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert_eq!(record.observed_state, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Failed);
    assert_eq!(record.restart_count, 1);
    assert_eq!(record.next_restart_at, Some(109));
    assert!(record.launch_attempt_id.is_none());
    assert!(record.runtime_pid.is_none());
}

#[tokio::test]
async fn host_capability_changes_are_rechecked_and_block_launch() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let original = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().unwrap();
    let lease = db.claim_runtime_workload(workload_id, "worker-capability", 102, 30).await.unwrap().unwrap();
    let mut changed = host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048);
    changed.capabilities.remove("seccomp");
    let updated = db.register_runtime_host(changed, 103).await.unwrap();
    assert_eq!(updated.host_generation, original.host_generation, "capability refresh is not a kernel boot incarnation change");
    assert!(db.prepare_runtime_launch(workload_id, "worker-capability", lease.fencing_token, Uuid::new_v4(), host_id, original.host_generation, 104, 30).await.unwrap().is_none());
    assert!(db.admit_runtime_workload(workload_id, 1, host_id, 105, 30).await.unwrap().is_none());
}


#[tokio::test]
async fn reboot_during_creating_invalidates_the_pre_boot_launch_attempt() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let first_host = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().unwrap();
    let lease = db.claim_runtime_workload(workload_id, "node-crash", 102, 30).await.unwrap().unwrap();
    let attempt = Uuid::new_v4();
    db.prepare_runtime_launch(workload_id, "node-crash", lease.fencing_token, attempt, host_id, first_host.host_generation, 103, 30).await.unwrap().unwrap();
    let creating = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert_eq!(creating.launch_attempt_boot_id.as_deref(), Some(BOOT_A));
    let next_host = db.register_runtime_host(host(host_id, BOOT_B, 2 * 1024 * 1024 * 1024, 2048), 200).await.unwrap();
    let next_lease = db.claim_runtime_workload(workload_id, "node-recover", 201, 30).await.unwrap().unwrap();
    assert!(db.clear_identity_after_host_reboot(workload_id, "node-recover", next_lease.fencing_token, host_id, BOOT_B, next_host.host_generation, 202).await.unwrap());
    let recovered = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert_eq!(recovered.observed_state, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Orphaned);
    assert!(recovered.launch_attempt_id.is_none());
    assert!(recovered.launch_attempt_boot_id.is_none());
}


#[tokio::test]
async fn a_successor_must_reissue_the_same_inflight_attempt_before_commit() {
    let db = SqliteState::open_in_memory().await.unwrap();
    let host_id = Uuid::new_v4();
    let enrolled = db.register_runtime_host(host(host_id, BOOT_A, 2 * 1024 * 1024 * 1024, 2048), 100).await.unwrap();
    let (workload_id, _) = create_workload(&db).await;
    db.admit_runtime_workload(workload_id, 1, host_id, 101, 30).await.unwrap().unwrap();
    let first = db.claim_runtime_workload(workload_id, "worker-old", 102, 30).await.unwrap().unwrap();
    let attempt = Uuid::new_v4();
    db.prepare_runtime_launch(workload_id, "worker-old", first.fencing_token, attempt, host_id, enrolled.host_generation, 103, 30).await.unwrap().unwrap();
    let successor = db.claim_runtime_workload(workload_id, "worker-new", 134, 30).await.unwrap().unwrap();
    assert!(successor.fencing_token > first.fencing_token);
    // A stale attempt cannot commit process identity with the old fence.
    assert!(!db.record_runtime_process_identity(workload_id, "worker-old", first.fencing_token, attempt, host_id, enrolled.host_generation, 1234, 98765, BOOT_A, 4026532000, 135).await.unwrap());
    // The successor must adopt the recorded attempt ID, not mint a duplicate.
    let permit = db.prepare_runtime_launch(workload_id, "worker-new", successor.fencing_token, attempt, host_id, enrolled.host_generation, 136, 30).await.unwrap().unwrap();
    assert_eq!(permit.attempt_id, attempt);
    assert!(db.record_runtime_process_identity(workload_id, "worker-new", successor.fencing_token, attempt, host_id, enrolled.host_generation, 1234, 98765, BOOT_A, 4026532000, 137).await.unwrap());
    let record = db.get_runtime_workload(workload_id).await.unwrap().unwrap();
    assert_eq!(record.observed_state, sovereign_storage_sqlite::workload_registry::ObservedWorkloadState::Running);
    assert_eq!(record.runtime_pid, Some(1234));
}

