use sovereign_core::domain::{
    derive_step_command_id, AdvanceRemoteDeploymentSaga, AgentCommand, AgentCommandState,
    AppEnv, CommandAck, NewApp, NewDeployment, NewJob, NewRemoteDeploymentSaga,
    NewRemoteDeploymentStepReceipt, NewServer, RemoteDeployPhase, RemoteDeploySpec,
    ServerRole, Strategy, Timestamp,
};
use sovereign_core::ports::{container_name, JobPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;

async fn fresh(tag: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SqliteState::open_in_memory_named(&format!("remote-saga-{}-{tag}-{n}", std::process::id()))
        .await.unwrap()
}

async fn fixtures(store: &SqliteState) -> (sovereign_core::domain::App, sovereign_core::domain::Server, sovereign_core::domain::Deployment) {
    let app = store.create_app(NewApp {
        name: "saga-test".into(), owner: "user:test".into(), env: AppEnv::Dev,
        image_ref: Some("registry.example/app:v1".into()), config_yaml: "name: saga-test".into(),
        port: 8080, ..Default::default()
    }, "user:test").await.unwrap();
    let server = store.add_server(NewServer {
        id: None, hostname: "saga-worker".into(), role: ServerRole::Agent,
        api_url: "https://saga-worker.example:8443".into(), cpu_cores: Some(4), mem_mb: Some(8192),
        disk_gb: Some(100), cloud_provider: None, cloud_region: None, cloud_instance_id: None, ssh_key_id: None,
    }).await.unwrap();
    let deployment = store.begin_deployment(NewDeployment {
        app_id: app.id, image_ref: "registry.example/app:v1".into(), strategy: Strategy::BlueGreen,
        triggered_by: "user:test".into(), risk_score: None, job_id: None,
    }, "user:test").await.unwrap();
    (app, server, deployment)
}

async fn receipt_job(
    store: &SqliteState,
    server: &sovereign_core::domain::Server,
    deployment: &sovereign_core::domain::Deployment,
    key: &str,
) -> (sovereign_core::domain::JobId, i64) {
    let submitted = store.submit_job(
        NewJob::new("deploy.remote", "user:test")
            .target_server(server.id)
            .idempotent(key),
    ).await.unwrap();
    store.set_deployment_job_id(deployment.id, submitted.id).await.unwrap();
    let claim = store.claim_job("receipt-worker", 300, Timestamp::now()).await.unwrap().unwrap();
    (claim.job.id, claim.fencing_token)
}

async fn record_step_receipt(
    store: &SqliteState,
    app: &sovereign_core::domain::App,
    server: &sovereign_core::domain::Server,
    deployment: &sovereign_core::domain::Deployment,
    job_id: sovereign_core::domain::JobId,
    job_fence: i64,
    spec: &RemoteDeploySpec,
    kind: &str,
    result: serde_json::Value,
) {
    use sha2::Digest;
    let spec_sha256 = spec.sha256().unwrap();
    let mut params = serde_json::json!({"context": {"spec": spec, "spec_sha256": spec_sha256}});
    if kind != "deploy.image_pull" {
        params["pinned_image_ref"] = result.get("image_ref").cloned()
            .or_else(|| Some(serde_json::json!("registry.example/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")))
            .unwrap();
    }
    let params_json = serde_json::to_string(&params).unwrap();
    let params_sha256 = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
    let now = Timestamp::now();
    let command_id = derive_step_command_id(job_id, job_fence, kind);
    store.enqueue_command(AgentCommand {
        id: command_id, server_id: server.id, job_id, fencing_token: job_fence,
        step_key: kind.into(), kind: kind.into(), params_json: params_json.clone(),
        state: AgentCommandState::Pending, created_at: now, dispatched_at: None, acked_at: None,
        error_class: None, error: None, result_json: None,
    }).await.unwrap();
    assert!(store.mark_dispatched(command_id, now, 60).await.unwrap());
    assert_eq!(store.record_ack(command_id, server.id, CommandAck {
        fencing_token: job_fence, state: AgentCommandState::Acked,
        error_class: None, error: None, result: Some(result.clone()),
    }, Timestamp(now.as_secs() + 1)).await.unwrap(), sovereign_core::ports::Fenced::Applied);
    store.record_remote_deployment_step_receipt(NewRemoteDeploymentStepReceipt {
        app_id: app.id, deployment_id: deployment.id, step_key: kind.into(), server_id: server.id,
        deployment_fence: spec.deployment_fence, spec_sha256, kind: kind.into(), params_sha256,
        command_id, job_id, job_fencing_token: job_fence, result,
    }).await.unwrap();
}

fn image_pull_result(
    app: &sovereign_core::domain::App,
    server: &sovereign_core::domain::Server,
    deployment: &sovereign_core::domain::Deployment,
    spec: &RemoteDeploySpec,
) -> serde_json::Value {
    serde_json::json!({
        "receipt_schema_version": 1, "step": "deploy.image_pull", "app_id": app.id,
        "deployment_id": deployment.id, "server_id": server.id,
        "deployment_fence": spec.deployment_fence, "spec_sha256": spec.sha256().unwrap(),
        "requested_image_ref": spec.image_ref,
        "pinned_image_ref": "registry.example/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    })
}

#[tokio::test]
async fn deployment_step_receipt_is_immutable_and_reused_after_job_reclaim() {
    use sha2::Digest;

    let store = fresh("step-receipt-reclaim").await;
    let app = store.create_app(NewApp {
        name: "receipt-test".into(), owner: "user:test".into(), env: AppEnv::Dev,
        image_ref: Some("registry.example/app:v1".into()), config_yaml: "name: receipt-test".into(),
        port: 8080, ..Default::default()
    }, "user:test").await.unwrap();
    let server = store.add_server(NewServer {
        id: None, hostname: "receipt-worker".into(), role: ServerRole::Agent,
        api_url: "https://receipt-worker.example:8443".into(), cpu_cores: Some(4), mem_mb: Some(8192),
        disk_gb: Some(100), cloud_provider: None, cloud_region: None, cloud_instance_id: None, ssh_key_id: None,
    }).await.unwrap();
    let submitted = store.submit_job(
        NewJob::new("deploy.remote", "user:test")
            .target_server(server.id).idempotent("receipt-test-job"),
    ).await.unwrap();
    let now = Timestamp::now();
    let first_claim = store.claim_job("receipt-worker-1", 300, now).await.unwrap().unwrap();
    let first_fence = first_claim.job.fencing_token;
    let deployment = store.begin_deployment(NewDeployment {
        app_id: app.id, image_ref: "registry.example/app:v1".into(), strategy: Strategy::BlueGreen,
        triggered_by: "user:test".into(), risk_score: None, job_id: Some(submitted.id),
    }, "user:test").await.unwrap();

    let spec = RemoteDeploySpec {
        schema_version: 3, app_id: app.id, deployment_id: deployment.id, server_id: server.id,
        fencing_token: 0, deployment_fence: 3, image_ref: "registry.example/app:v1".into(),
        container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let spec_json = spec.canonical_json().unwrap();
    let spec_sha256 = spec.sha256().unwrap();
    store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id,
        fencing_token: first_fence, deployment_fence: 3, spec_sha256: spec_sha256.clone(),
        spec_json, requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();

    let params = serde_json::json!({"context": {"spec": spec, "spec_sha256": spec_sha256}});
    let params_json = serde_json::to_string(&params).unwrap();
    let params_sha256 = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
    let step_key = "deploy.image_pull";
    let kind = "deploy.image_pull";
    let command_id = derive_step_command_id(submitted.id, first_fence, step_key);
    store.enqueue_command(AgentCommand {
        id: command_id, server_id: server.id, job_id: submitted.id,
        fencing_token: first_fence, step_key: step_key.into(), kind: kind.into(),
        params_json: params_json.clone(), state: AgentCommandState::Pending,
        created_at: now, dispatched_at: None, acked_at: None,
        error_class: None, error: None, result_json: None,
    }).await.unwrap();
    assert!(store.mark_dispatched(command_id, now, 60).await.unwrap());
    let result = serde_json::json!({
        "receipt_schema_version": 1, "step": kind, "app_id": app.id,
        "deployment_id": deployment.id, "server_id": server.id, "deployment_fence": 3,
        "spec_sha256": spec_sha256,
        "requested_image_ref": "registry.example/app:v1",
        "pinned_image_ref": format!("registry.example/app@sha256:{}", "a".repeat(64)),
    });
    assert_eq!(store.record_ack(command_id, server.id, CommandAck {
        fencing_token: first_fence, state: AgentCommandState::Acked,
        error_class: None, error: None, result: Some(result.clone()),
    }, Timestamp(now.as_secs() + 1)).await.unwrap(), sovereign_core::ports::Fenced::Applied);

    let first_receipt = store.record_remote_deployment_step_receipt(NewRemoteDeploymentStepReceipt {
        app_id: app.id, deployment_id: deployment.id, step_key: step_key.into(), server_id: server.id,
        deployment_fence: 3, spec_sha256: spec_sha256.clone(), kind: kind.into(),
        params_sha256: params_sha256.clone(), command_id, job_id: submitted.id,
        job_fencing_token: first_fence, result: result.clone(),
    }).await.unwrap();
    assert_eq!(first_receipt.command_id, command_id);
    assert_eq!(first_receipt.job_fencing_token, first_fence);

    // Simulate expiry/reclaim with a deterministic future clock. The retry
    // retains the same job/deployment/spec but acquires a new job fence.
    let reclaim_at = Timestamp(now.as_secs() + 400);
    assert!(store.reclaim_expired_leases(reclaim_at).await.unwrap().contains(&submitted.id));
    assert_eq!(store.rearm_retryables(Timestamp(now.as_secs() + 500)).await.unwrap().len(), 1);
    let retry_claim = store.claim_job("receipt-worker-2", 300, Timestamp(now.as_secs() + 501)).await.unwrap().unwrap();
    let retry_fence = retry_claim.job.fencing_token;
    assert!(retry_fence > first_fence);

    let retry_command_id = derive_step_command_id(submitted.id, retry_fence, step_key);
    store.enqueue_command(AgentCommand {
        id: retry_command_id, server_id: server.id, job_id: submitted.id,
        fencing_token: retry_fence, step_key: step_key.into(), kind: kind.into(),
        params_json: params_json.clone(), state: AgentCommandState::Pending,
        created_at: Timestamp(now.as_secs() + 502), dispatched_at: None, acked_at: None,
        error_class: None, error: None, result_json: None,
    }).await.unwrap();
    assert!(store.mark_dispatched(retry_command_id, Timestamp(now.as_secs() + 502), 60).await.unwrap());
    assert_eq!(store.record_ack(retry_command_id, server.id, CommandAck {
        fencing_token: retry_fence, state: AgentCommandState::Acked,
        error_class: None, error: None, result: Some(result.clone()),
    }, Timestamp(now.as_secs() + 503)).await.unwrap(), sovereign_core::ports::Fenced::Applied);

    let reused = store.record_remote_deployment_step_receipt(NewRemoteDeploymentStepReceipt {
        app_id: app.id, deployment_id: deployment.id, step_key: step_key.into(), server_id: server.id,
        deployment_fence: 3, spec_sha256, kind: kind.into(), params_sha256,
        command_id: retry_command_id, job_id: submitted.id,
        job_fencing_token: retry_fence, result: result.clone(),
    }).await.unwrap();
    assert_eq!(reused.command_id, command_id, "first accepted command remains canonical receipt provenance");
    assert_eq!(reused.job_fencing_token, first_fence, "receipt does not get rewritten to the retry fence");

    let stored = store.get_remote_deployment_step_receipt(deployment.id, step_key).await.unwrap().unwrap();
    assert_eq!(stored.result_json, result.to_string());
    assert_eq!(stored.deployment_fence, 3);
}

#[tokio::test]
async fn saga_cannot_advance_runtime_effect_phase_without_acknowledged_step_receipt() {
    let store = fresh("receipt-required").await;
    let (app, server, deployment) = fixtures(&store).await;
    let spec = RemoteDeploySpec {
        schema_version: 3, app_id: app.id, deployment_id: deployment.id,
        server_id: server.id, fencing_token: 0, deployment_fence: 1,
        image_ref: "registry.example/app:v1".into(), container_port: 8080,
        health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(), runtime_policy: Default::default(),
    };
    let (_job_id, job_fence) = receipt_job(&store, &server, &deployment, "saga-missing-receipt").await;
    let spec_json = spec.canonical_json().unwrap();
    store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id,
        fencing_token: job_fence, deployment_fence: 1, spec_sha256: spec.sha256().unwrap(),
        spec_json, requested_image_ref: spec.image_ref.clone(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();

    let advanced = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImageResolved,
        pinned_image_ref: Some(format!("registry.example/app@sha256:{}", "d".repeat(64))),
        container_id: None, host_port: None, health_evidence: None,
        proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(advanced.is_err(), "caller-supplied image digest must not replace an acknowledged worker receipt");
    assert_eq!(store.list_remote_deployment_saga_events(deployment.id, 10).await.unwrap().len(), 1,
        "failed receipt gate must not append a phase event");
}

#[tokio::test]
async fn saga_phase_requires_current_live_attempt_but_reuses_prior_semantic_receipt() {
    let store = fresh("phase-current-job-fence").await;
    let (app, server, deployment) = fixtures(&store).await;
    let spec = RemoteDeploySpec {
        schema_version: 3, app_id: app.id, deployment_id: deployment.id, server_id: server.id,
        fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(),
        container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(), runtime_policy: Default::default(),
    };
    let (job_id, first_fence) = receipt_job(&store, &server, &deployment, "saga-phase-reclaim").await;
    let spec_json = spec.canonical_json().unwrap();
    store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id,
        fencing_token: first_fence, deployment_fence: 1, spec_sha256: spec.sha256().unwrap(),
        spec_json, requested_image_ref: spec.image_ref.clone(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();
    let image_receipt = image_pull_result(&app, &server, &deployment, &spec);
    record_step_receipt(&store, &app, &server, &deployment, job_id, first_fence, &spec,
        "deploy.image_pull", image_receipt.clone()).await;
    let pinned = image_receipt["pinned_image_ref"].as_str().unwrap().to_string();

    let reclaim_at = Timestamp(Timestamp::now().as_secs() + 400);
    assert!(store.reclaim_expired_leases(reclaim_at).await.unwrap().contains(&job_id));
    assert_eq!(store.rearm_retryables(Timestamp(reclaim_at.as_secs() + 100)).await.unwrap().len(), 1);

    let stale = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: first_fence,
        next_phase: RemoteDeployPhase::ImageResolved, pinned_image_ref: Some(pinned.clone()),
        container_id: None, host_port: None, health_evidence: None, proxy_generation: None,
        failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(stale.is_err(), "expired attempt cannot advance saga using its old receipt");

    let retry_claim_at = Timestamp(reclaim_at.as_secs() + 101);
    let retry = store.claim_job("phase-retry-worker", 300, retry_claim_at).await.unwrap().unwrap();
    assert!(retry.fencing_token > first_fence);
    let advanced = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: retry.fencing_token,
        next_phase: RemoteDeployPhase::ImageResolved, pinned_image_ref: Some(pinned),
        container_id: None, host_port: None, health_evidence: None, proxy_generation: None,
        failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    assert_eq!(advanced.fencing_token, retry.fencing_token);
    assert_eq!(advanced.phase, RemoteDeployPhase::ImageResolved);
}

#[tokio::test]
async fn saga_persists_happy_path_steps_and_immutable_event_evidence() {
    let store = fresh("happy").await;
    let (app, server, deployment) = fixtures(&store).await;
    let spec = RemoteDeploySpec { schema_version: 3, app_id: app.id, deployment_id: deployment.id,
        server_id: server.id, fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(),
        container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let spec_json = spec.canonical_json().unwrap();
    let spec_sha256 = spec.sha256().unwrap();
    let (job_id, job_fence) = receipt_job(&store, &server, &deployment, "saga-happy-receipts").await;
    let saga = store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id, fencing_token: job_fence, deployment_fence: 1,
        spec_sha256, spec_json,
        requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();
    assert_eq!(saga.generation, 1);
    assert_eq!(saga.fencing_token, job_fence);
    assert_eq!(saga.phase, RemoteDeployPhase::IntentRecorded);
    let image_receipt = image_pull_result(&app, &server, &deployment, &spec);
    record_step_receipt(&store, &app, &server, &deployment, job_id, job_fence, &spec,
        "deploy.image_pull", image_receipt.clone()).await;
    let pinned = image_receipt["pinned_image_ref"].as_str().unwrap().to_string();

    let resolved = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImageResolved,
        pinned_image_ref: Some(pinned.clone()), container_id: None, host_port: None,
        health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    assert_eq!(resolved.generation, 2);

    let pulled = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 2, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImagePulled,
        pinned_image_ref: Some(pinned),
        container_id: None, host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    assert_eq!(pulled.fencing_token, job_fence);
    assert_eq!(pulled.generation, 3);
    let events = store.list_remote_deployment_saga_events(deployment.id, 100).await.unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].from_phase, Some(RemoteDeployPhase::ImageResolved));
    assert_eq!(events[2].to_phase, RemoteDeployPhase::ImagePulled);
}

#[tokio::test]
async fn saga_rejects_stale_generation_fence_and_skipped_phase() {
    let store = fresh("stale").await;
    let (app, server, deployment) = fixtures(&store).await;
    let stale = RemoteDeploySpec { schema_version: 3, app_id: app.id, deployment_id: deployment.id,
        server_id: server.id, fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(),
        container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let stale_spec = stale.canonical_json().unwrap();
    let stale_hash = stale.sha256().unwrap();
    let (_job_id, job_fence) = receipt_job(&store, &server, &deployment, "saga-stale-generation").await;
    store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id, fencing_token: job_fence, deployment_fence: 1,
        spec_sha256: stale_hash,
        spec_json: stale_spec,
        requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();

    let stale_generation = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 0, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImageResolved, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(stale_generation.is_err());

    let stale_fence = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: job_fence.saturating_sub(1),
        next_phase: RemoteDeployPhase::ImageResolved, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(stale_fence.is_err());

    let skipped = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: 1, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ContainerStarted, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(skipped.is_err());
}

#[tokio::test]
async fn saga_recovery_scan_excludes_terminal_states() {
    let store = fresh("recovery").await;
    let (app, server, deployment) = fixtures(&store).await;
    let recovery = RemoteDeploySpec { schema_version: 3, app_id: app.id, deployment_id: deployment.id,
        server_id: server.id, fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(),
        container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
        strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let recovery_spec = recovery.canonical_json().unwrap();
    let recovery_hash = recovery.sha256().unwrap();
    store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id, fencing_token: 1, deployment_fence: 1,
        spec_sha256: recovery_hash, spec_json: recovery_spec,
        requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();
    let recovery = store.list_recoverable_remote_deployment_sagas(999).await.unwrap();
    assert_eq!(recovery.len(), 1);
    assert_eq!(recovery[0].phase, RemoteDeployPhase::IntentRecorded);
}


#[tokio::test]
async fn saga_refuses_unverified_promotion_and_requires_compensation_receipt() {
    let store = fresh("compensation").await;
    let (app, server, deployment) = fixtures(&store).await;
    let spec = RemoteDeploySpec {
        schema_version: 3, app_id: app.id, deployment_id: deployment.id, server_id: server.id,
        fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(), container_port: 8080,
        health_path: "/health".into(), health_timeout_seconds: 30, strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let spec_json = spec.canonical_json().unwrap();
    let spec_sha256 = spec.sha256().unwrap();
    let (_job_id, job_fence) = receipt_job(&store, &server, &deployment, "saga-compensation-live-lease").await;
    let mut saga = store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id, fencing_token: job_fence, deployment_fence: 1,
        spec_sha256, spec_json, requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();
    assert_eq!(saga.fencing_token, job_fence, "creation must persist the caller's actual fence");

    saga = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: saga.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensating, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None,
        failure_reason: Some("pre_effect_abort".into()), compensation_evidence: None,
    }).await.unwrap();
    let missing_evidence = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: saga.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensated, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None,
        failure_reason: None, compensation_evidence: None,
    }).await;
    assert!(missing_evidence.is_err());

    let compensated = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: saga.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensated, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None,
        failure_reason: None, compensation_evidence: Some(serde_json::json!({"no_effect": true})),
    }).await.unwrap();
    assert_eq!(compensated.phase, RemoteDeployPhase::Compensated);
}

#[tokio::test]
async fn saga_cannot_enter_promotion_without_remote_proxy_contract() {
    use sovereign_core::domain::RemoteDeployPhase::*;
    assert!(!HealthVerified.can_transition_to(PromotionPrepared));
    assert!(!PromotionPrepared.can_transition_to(Promoted));
    assert!(Promoted.can_transition_to(NeedsOperator));
}

#[tokio::test]
async fn saga_image_pull_compensation_does_not_claim_no_external_effect() {
    let store = fresh("image-compensation").await;
    let (app, server, deployment) = fixtures(&store).await;
    let spec = RemoteDeploySpec {
        schema_version: 3, app_id: app.id, deployment_id: deployment.id, server_id: server.id,
        fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(), container_port: 8080,
        health_path: "/health".into(), health_timeout_seconds: 30, strategy: "bluegreen".into(),
            runtime_policy: Default::default(),
        };
    let spec_json = spec.canonical_json().unwrap();
    let (job_id, job_fence) = receipt_job(&store, &server, &deployment, "saga-image-compensation").await;
    let saga = store.create_remote_deployment_saga(NewRemoteDeploymentSaga {
        deployment_id: deployment.id, app_id: app.id, server_id: server.id, fencing_token: job_fence, deployment_fence: 1,
        spec_sha256: spec.sha256().unwrap(), spec_json,
        requested_image_ref: "registry.example/app:v1".into(),
        container_name: container_name(app.id, deployment.id),
    }).await.unwrap();
    let image_receipt = image_pull_result(&app, &server, &deployment, &spec);
    record_step_receipt(&store, &app, &server, &deployment, job_id, job_fence, &spec,
        "deploy.image_pull", image_receipt.clone()).await;
    let digest = image_receipt["pinned_image_ref"].as_str().unwrap().to_string();
    let resolved = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: saga.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImageResolved, pinned_image_ref: Some(digest.clone()), container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    let pulled = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: resolved.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::ImagePulled, pinned_image_ref: Some(digest.into()), container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    let compensating = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: pulled.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensating, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None, compensation_evidence: None,
    }).await.unwrap();
    let dishonest = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: compensating.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensated, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None,
        compensation_evidence: Some(serde_json::json!({"no_effect": true})),
    }).await;
    assert!(dishonest.is_err(), "image pull is an external effect and cannot use no_effect");
    let compensated = store.advance_remote_deployment_saga(AdvanceRemoteDeploymentSaga {
        deployment_id: deployment.id, expected_generation: compensating.generation, fencing_token: job_fence,
        next_phase: RemoteDeployPhase::Compensated, pinned_image_ref: None, container_id: None,
        host_port: None, health_evidence: None, proxy_generation: None, failure_reason: None,
        compensation_evidence: Some(serde_json::json!({
            "image_ref": digest, "image_retained": true, "workload_absent": true,
        })),
    }).await.unwrap();
    assert_eq!(compensated.phase, RemoteDeployPhase::Compensated);
}

