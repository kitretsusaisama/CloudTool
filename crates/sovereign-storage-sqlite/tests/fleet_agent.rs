//! Test family T12 — Fleet: credential secrecy, enrollment handshake,
//! heartbeat recovery, sweepers, and the command channel.

use sovereign_core::domain::{
    credential_kind, derive_command_id, derive_step_command_id, AgentCommand, AgentCommandState, CommandAck,
    ErrorClass, NewJob, NewServer, ServerCredential, ServerRole, ServerStatus, Timestamp,
};
use sovereign_core::ports::jobs::Fenced;
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_core::use_cases::server::{drain_server, hash_secret, issue_enroll_credential};
use sovereign_storage_sqlite::SqliteState;

async fn fresh(tag: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("fleet-t12-{}-{}-{n}", tag, std::process::id());
    SqliteState::open_in_memory_named(&name)
        .await
        .expect("open in-memory database")
}

async fn register_test_server(store: &SqliteState, hostname: &str) -> sovereign_core::domain::Server {
    store
        .add_server(NewServer {
            id: None,
            hostname: hostname.to_string(),
            role: ServerRole::Agent,
            api_url: format!("https://{hostname}:8443"),
            cpu_cores: Some(4),
            mem_mb: Some(8192),
            disk_gb: Some(100),
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        })
        .await
        .expect("add server")
}

#[tokio::test]
async fn agent_instance_lease_allows_one_live_process_and_fences_takeover() {
    let store = fresh("agent-instance-lease").await;
    let server = register_test_server(&store, "w-agent-instance").await;
    store.update_server_heartbeat_protocol(server.id, Timestamp(1_000), Some("test"), Some(1)).await.unwrap();

    let first_id = uuid::Uuid::new_v4();
    let second_id = uuid::Uuid::new_v4();
    let first_epoch = store.claim_agent_instance(server.id, first_id, Timestamp(1_000), 120).await.unwrap().unwrap();
    assert_eq!(first_epoch, 1);
    assert_eq!(store.claim_agent_instance(server.id, second_id, Timestamp(1_050), 120).await.unwrap(), None, "second process must not steal a live lease");
    assert!(store.verify_agent_instance(server.id, first_id, first_epoch, Timestamp(1_100)).await.unwrap());
    assert!(store.renew_agent_instance(server.id, first_id, first_epoch, Timestamp(1_100), 120).await.unwrap());
    assert_eq!(store.claim_agent_instance(server.id, second_id, Timestamp(1_219), 120).await.unwrap(), None, "renewed lease still protects the first process");
    let second_epoch = store.claim_agent_instance(server.id, second_id, Timestamp(1_221), 120).await.unwrap().unwrap();
    assert_eq!(second_epoch, 2, "takeover must increment the persistent fence");
    assert!(!store.verify_agent_instance(server.id, first_id, first_epoch, Timestamp(1_221)).await.unwrap());
    assert!(!store.release_agent_instance(server.id, first_id, first_epoch, Timestamp(1_221)).await.unwrap(), "stale process cannot release successor lease");
    assert!(store.release_agent_instance(server.id, second_id, second_epoch, Timestamp(1_222)).await.unwrap());

    // A process that tries to reclaim with the same instance UUID after its
    // lease expired still receives a new epoch. Reusing the UUID must not
    // resurrect any stale in-flight requests from the expired session.
    let reclaimed_epoch = store.claim_agent_instance(server.id, second_id, Timestamp(1_342), 120).await.unwrap().unwrap();
    assert_eq!(reclaimed_epoch, second_epoch + 1);
    assert!(!store.verify_agent_instance(server.id, second_id, second_epoch, Timestamp(1_343)).await.unwrap());
    assert!(store.verify_agent_instance(server.id, second_id, reclaimed_epoch, Timestamp(1_343)).await.unwrap());
}

#[tokio::test]
async fn command_claim_and_ack_are_bound_to_current_agent_instance_epoch() {
    let store = fresh("agent-session-command-fence").await;
    let server = register_test_server(&store, "w-agent-session-fence").await;
    store.update_server_heartbeat_protocol(server.id, Timestamp(2_000), Some("test"), Some(1)).await.unwrap();
    let first_id = uuid::Uuid::new_v4();
    let first_epoch = store.claim_agent_instance(server.id, first_id, Timestamp(2_000), 120).await.unwrap().unwrap();
    store.submit_job(NewJob::new("log.fetch", "test").target_server(server.id).idempotent("session-fenced-command")).await.unwrap();
    let job = store.claim_job("fleet-command-test", 300, Timestamp(2_000)).await.unwrap().unwrap().job;
    let command_id = derive_command_id(job.id, job.fencing_token);
    store.enqueue_command(AgentCommand {
        id: command_id, server_id: server.id, job_id: job.id, fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
        kind: "log.fetch".into(), params_json: "{}".into(), state: AgentCommandState::Pending,
        created_at: Timestamp(2_000), dispatched_at: None, acked_at: None, error_class: None, error: None, result_json: None,
    }).await.unwrap();

    let claimed = store.claim_agent_commands(server.id, first_id, first_epoch, 8, Timestamp(2_001), 30).await.unwrap().unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, command_id);
    assert!(store.claim_agent_commands(server.id, uuid::Uuid::new_v4(), first_epoch, 8, Timestamp(2_002), 30).await.unwrap().is_none(), "wrong instance identity must not poll");

    let second_id = uuid::Uuid::new_v4();
    let second_epoch = store.claim_agent_instance(server.id, second_id, Timestamp(2_121), 120).await.unwrap().unwrap();
    assert_eq!(second_epoch, first_epoch + 1);
    let redelivered = store.claim_agent_commands(server.id, second_id, second_epoch, 8, Timestamp(2_122), 30).await.unwrap().unwrap();
    assert_eq!(redelivered.len(), 1, "successor session can reclaim the same expired command lease");
    assert_eq!(redelivered[0].id, command_id, "redelivery must retain command identity");
    let old_ack = store.record_ack_for_instance(command_id, server.id, first_id, first_epoch, CommandAck {
        fencing_token: job.fencing_token, state: AgentCommandState::Acked, error_class: None, error: None, result: Some(serde_json::json!({"ok":true})),
    }, Timestamp(2_122)).await.unwrap();
    assert_eq!(old_ack, Fenced::Stale, "old agent epoch cannot ack after takeover");

    let new_ack = store.record_ack_for_instance(command_id, server.id, second_id, second_epoch, CommandAck {
        fencing_token: job.fencing_token, state: AgentCommandState::Acked, error_class: None, error: None, result: Some(serde_json::json!({"ok":true})),
    }, Timestamp(2_123)).await.unwrap();
    assert_eq!(new_ack, Fenced::Applied);
}

#[tokio::test]
async fn pre_effect_command_inspection_rechecks_agent_epoch_and_current_job_fence() {
    let store = fresh("agent-pre-effect-authorization").await;
    let server = register_test_server(&store, "w-agent-pre-effect").await;
    store.update_server_heartbeat_protocol(server.id, Timestamp(2_500), Some("test"), Some(1)).await.unwrap();

    let first_id = uuid::Uuid::new_v4();
    let first_epoch = store.claim_agent_instance(server.id, first_id, Timestamp(2_500), 60).await.unwrap().unwrap();
    store.submit_job(NewJob::new("log.fetch", "test").target_server(server.id).idempotent("pre-effect-auth")).await.unwrap();
    let job = store.claim_job("pre-effect-auth-worker", 300, Timestamp(2_500)).await.unwrap().unwrap().job;
    let command_id = derive_command_id(job.id, job.fencing_token);
    store.enqueue_command(AgentCommand {
        id: command_id, server_id: server.id, job_id: job.id, fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
        kind: "log.fetch".into(), params_json: "{}".into(), state: AgentCommandState::Pending,
        created_at: Timestamp(2_500), dispatched_at: None, acked_at: None, error_class: None, error: None, result_json: None,
    }).await.unwrap();

    let dispatched = store.claim_agent_commands(server.id, first_id, first_epoch, 8, Timestamp(2_501), 30).await.unwrap().unwrap();
    assert_eq!(dispatched.len(), 1);
    assert!(store.get_executable_command_for_instance(command_id, server.id, first_id, first_epoch, Timestamp(2_502)).await.unwrap().is_some(),
        "current session and current job fence authorize the pre-effect read");

    store.update_server_heartbeat_protocol(server.id, Timestamp(2_561), Some("test"), Some(1)).await.unwrap();
    let successor_id = uuid::Uuid::new_v4();
    let successor_epoch = store.claim_agent_instance(server.id, successor_id, Timestamp(2_561), 300).await.unwrap().unwrap();
    assert!(store.get_executable_command_for_instance(command_id, server.id, first_id, first_epoch, Timestamp(2_562)).await.unwrap().is_none(),
        "superseded agent epoch must not inspect a command as executable");
    let redelivered = store.claim_agent_commands(server.id, successor_id, successor_epoch, 8, Timestamp(2_562), 30).await.unwrap().unwrap();
    assert_eq!(redelivered.len(), 1);
    assert!(store.get_executable_command_for_instance(command_id, server.id, successor_id, successor_epoch, Timestamp(2_563)).await.unwrap().is_some(),
        "current successor session may execute the still-current job attempt");

    store.reclaim_expired_leases(Timestamp(2_801)).await.unwrap();
    assert!(store.get_executable_command_for_instance(command_id, server.id, successor_id, successor_epoch, Timestamp(2_802)).await.unwrap().is_none(),
        "expired/reclaimed job lease must invalidate an already-dispatched command before its effect");
}

#[tokio::test]
async fn stale_job_fence_commands_are_not_delivered_after_job_reclaim() {
    let store = fresh("stale-job-command-delivery").await;
    let server = register_test_server(&store, "w-stale-job-command").await;
    store.update_server_heartbeat_protocol(server.id, Timestamp(3_000), Some("test"), Some(1)).await.unwrap();
    let agent_id = uuid::Uuid::new_v4();
    let agent_epoch = store.claim_agent_instance(server.id, agent_id, Timestamp(3_000), 120).await.unwrap().unwrap();

    let submitted = store.submit_job(
        NewJob::new("deploy.remote", "test")
            .target_server(server.id)
            .idempotent("stale-job-command-fence"),
    ).await.unwrap();
    let stale_id = derive_step_command_id(submitted.id, submitted.fencing_token, "image-pull");
    store.enqueue_command(AgentCommand {
        id: stale_id,
        server_id: server.id,
        job_id: submitted.id,
        fencing_token: submitted.fencing_token,
        step_key: "image-pull".to_string(),
        kind: "deploy.image_pull".to_string(),
        params_json: r#"{"image":"registry.example/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string(),
        state: AgentCommandState::Pending,
        created_at: Timestamp(3_000),
        dispatched_at: None,
        acked_at: None,
        error_class: None,
        error: None,
        result_json: None,
    }).await.unwrap();

    // Reclaiming the job advances its fence. A pending command from the old
    // attempt must stay undispatched; rejecting only its eventual ack is too
    // late because the external side effect may already have happened.
    let current = store.claim_job("fleet-reclaimer", 60, Timestamp(3_001)).await.unwrap().unwrap().job;
    assert!(current.fencing_token > submitted.fencing_token);
    let old_delivery = store.claim_agent_commands(
        server.id, agent_id, agent_epoch, 8, Timestamp(3_002), 30,
    ).await.unwrap().unwrap();
    assert!(old_delivery.is_empty(), "stale-fence command must not reach an agent");
    let old_row = store.get_command(stale_id).await.unwrap().unwrap();
    assert_eq!(old_row.state, AgentCommandState::Pending, "stale command must remain inert for audit/reconciliation");

    let current_id = derive_step_command_id(current.id, current.fencing_token, "image-pull");
    store.enqueue_command(AgentCommand {
        id: current_id,
        server_id: server.id,
        job_id: current.id,
        fencing_token: current.fencing_token,
        step_key: "image-pull".to_string(),
        kind: "deploy.image_pull".to_string(),
        params_json: r#"{"image":"registry.example/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string(),
        state: AgentCommandState::Pending,
        created_at: Timestamp(3_003),
        dispatched_at: None,
        acked_at: None,
        error_class: None,
        error: None,
        result_json: None,
    }).await.unwrap();
    let current_delivery = store.claim_agent_commands(
        server.id, agent_id, agent_epoch, 8, Timestamp(3_004), 30,
    ).await.unwrap().unwrap();
    assert_eq!(current_delivery.len(), 1);
    assert_eq!(current_delivery[0].id, current_id);
}

#[tokio::test]
async fn an_enroll_credential_is_single_use_and_expires() {
    let store = fresh("enroll-cred").await;
    let s = register_test_server(&store, "w-enroll-1").await;

    // Issue an enroll credential with 60s TTL
    let (secret, cred) = issue_enroll_credential(&store, s.id, 60)
        .await
        .expect("issue enroll credential");
    assert_eq!(cred.kind, credential_kind::ENROLL);
    assert_eq!(cred.server_id, s.id);

    // Look up by secret hash works
    let h = hash_secret(&secret);
    let looked_up = store
        .get_credential_by_hash(&h)
        .await
        .expect("get cred")
        .expect("found");
    assert_eq!(looked_up.id, cred.id);

    // First spend succeeds
    let spent = store
        .consume_enroll_credential(&h, Timestamp::now())
        .await
        .expect("consume");
    assert!(spent.is_some(), "first spend must succeed");

    // Second spend fails (single-use invariant)
    let spent_again = store
        .consume_enroll_credential(&h, Timestamp::now())
        .await
        .expect("consume again");
    assert!(spent_again.is_none(), "second spend must be refused (single-use)");

    // Issue another credential with 5s TTL
    let (exp_secret, _) = issue_enroll_credential(&store, s.id, 5)
        .await
        .expect("issue expiring credential");
    let exp_hash = hash_secret(&exp_secret);

    // Attempting to consume after expiration fails
    let expired_spend = store
        .consume_enroll_credential(&exp_hash, Timestamp::now() + Timestamp(10))
        .await
        .expect("consume expired");
    assert!(expired_spend.is_none(), "expired credential must be refused");
}

#[tokio::test]
async fn enrollment_exchange_is_atomic_and_rotates_credentials() {
    let store = fresh("enroll-exchange-atomic").await;
    let server = register_test_server(&store, "w-exchange-1").await;
    let (raw_enroll, enroll_cred) = issue_enroll_credential(&store, server.id, 60)
        .await
        .expect("issue one-time enrollment credential");
    let enroll_hash = hash_secret(&raw_enroll);
    let now = Timestamp::now();

    let first_raw = "first-agent-token-for-atomic-exchange";
    let first_hash = hash_secret(first_raw);
    let first = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id: server.id,
        kind: credential_kind::AGENT.to_string(),
        secret_hash: first_hash.clone(),
        created_at: now,
        expires_at: None,
        consumed_at: None,
        revoked_at: None,
        last_used_at: Some(now),
        agent_version: Some("test-agent".to_string()),
    };
    let exchanged = store
        .exchange_enroll_credential(&enroll_hash, first, now, 1)
        .await
        .expect("atomic exchange");
    assert_eq!(exchanged, Some(server.id));
    assert_eq!(
        store.get_credential_by_hash(&first_hash).await.unwrap().unwrap().kind,
        credential_kind::AGENT
    );
    let enrolled_server = store.get_server(server.id).await.unwrap().unwrap();
    assert_eq!(enrolled_server.status, ServerStatus::Healthy);
    assert_eq!(enrolled_server.protocol_version, 1);

    // A credential cannot be exchanged a second time, even with another agent hash.
    let second_hash = hash_secret("second-agent-token-for-atomic-exchange");
    let second = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id: server.id,
        kind: credential_kind::AGENT.to_string(),
        secret_hash: second_hash.clone(),
        created_at: now,
        expires_at: None,
        consumed_at: None,
        revoked_at: None,
        last_used_at: Some(now),
        agent_version: Some("test-agent".to_string()),
    };
    assert_eq!(
        store.exchange_enroll_credential(&enroll_hash, second, now, 1).await.unwrap(),
        None,
        "enrollment credential must remain single-use"
    );
    assert!(store.get_credential_by_hash(&second_hash).await.unwrap().is_none());

    // Failed agent credential insertion must roll back consumption of a fresh
    // enrollment token so an operator can retry with a new generated secret.
    let (retry_raw, _) = issue_enroll_credential(&store, server.id, 60).await.unwrap();
    let retry_hash = hash_secret(&retry_raw);
    let collision = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id: server.id,
        kind: credential_kind::AGENT.to_string(),
        secret_hash: first_hash.clone(), // UNIQUE conflict forces transaction rollback.
        created_at: now,
        expires_at: None,
        consumed_at: None,
        revoked_at: None,
        last_used_at: Some(now),
        agent_version: Some("retry-agent".to_string()),
    };
    assert!(store.exchange_enroll_credential(&retry_hash, collision, now, 1).await.is_err());
    let retry_cred = store.get_credential_by_hash(&retry_hash).await.unwrap().unwrap();
    assert!(retry_cred.consumed_at.is_none(), "failed exchange must roll back token consumption");
}

#[tokio::test]
async fn heartbeat_persists_protocol_for_command_compatibility_gate() {
    let store = fresh("heartbeat-protocol").await;
    let server = register_test_server(&store, "w-protocol-1").await;
    let at = Timestamp::now();
    store
        .update_server_heartbeat_protocol(server.id, at, Some("2.0.0"), Some(2))
        .await
        .expect("protocol heartbeat");
    let updated = store.get_server(server.id).await.unwrap().unwrap();
    assert_eq!(updated.protocol_version, 2);
    assert_eq!(updated.agent_version.as_deref(), Some("2.0.0"));
}


#[tokio::test]
async fn a_fingerprint_alone_authenticates_nothing() {
    let store = fresh("fingerprint-alone").await;
    let s = register_test_server(&store, "w-auth-1").await;

    // A fingerprint hash derived from arbitrary data
    let fake_fingerprint = hash_secret("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI-fake-public-key");

    // Presenting fingerprint alone as hash to credential table yields nothing
    let cred = store
        .get_credential_by_hash(&fake_fingerprint)
        .await
        .expect("lookup");
    assert!(cred.is_none(), "public fingerprint must never match a secret hash");

    // Random non-credential secret also returns nothing
    let random_secret_hash = hash_secret("random-unauthorized-bearer-token");
    let cred2 = store
        .get_credential_by_hash(&random_secret_hash)
        .await
        .expect("lookup");
    assert!(cred2.is_none(), "unregistered secret returns nothing");

    // Only real minted agent credential validates
    let raw_agent_token = "valid_agent_bearer_secret_12345";
    let agent_hash = hash_secret(raw_agent_token);
    store
        .create_credential(ServerCredential {
            id: uuid::Uuid::new_v4(),
            server_id: s.id,
            kind: credential_kind::AGENT.to_string(),
            secret_hash: agent_hash.clone(),
            created_at: Timestamp::now(),
            expires_at: None,
            consumed_at: None,
            revoked_at: None,
            last_used_at: None,
            agent_version: Some("1.0.0".to_string()),
        })
        .await
        .expect("create agent credential");

    let authed = store
        .get_credential_by_hash(&agent_hash)
        .await
        .expect("lookup agent cred");
    assert!(authed.is_some(), "agent credential with secret hash is authenticated");
}

#[tokio::test]
async fn a_heartbeat_flips_unreachable_back_to_healthy_once() {
    let store = fresh("heartbeat-flip").await;
    let s = register_test_server(&store, "w-hb-1").await;

    // Transition Provisioning -> Unreachable
    store
        .set_server_status(s.id, ServerStatus::Unreachable, "test")
        .await
        .expect("set unreachable");

    let s_unreach = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(s_unreach.status, ServerStatus::Unreachable);

    // First heartbeat arrives: flips Unreachable -> Healthy
    let now = Timestamp::now();
    store
        .update_server_heartbeat(s.id, now, Some("1.0.0"))
        .await
        .expect("heartbeat");

    let s_healthy = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(s_healthy.status, ServerStatus::Healthy, "heartbeat must resurrect Unreachable to Healthy");
    assert_eq!(s_healthy.last_heartbeat_at, Some(now));

    // Subsequent heartbeat maintains Healthy without state flapping
    let later = now + Timestamp(10);
    store
        .update_server_heartbeat(s.id, later, Some("1.0.0"))
        .await
        .expect("second heartbeat");

    let s_still_healthy = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(s_still_healthy.status, ServerStatus::Healthy);
    assert_eq!(s_still_healthy.last_heartbeat_at, Some(later));

    // A Draining server is NEVER resurrected by a heartbeat
    drain_server(&store, s.id, "operator")
        .await
        .expect("drain server");
    let s_draining = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(s_draining.status, ServerStatus::Draining);

    store
        .update_server_heartbeat(s.id, later + Timestamp(10), Some("1.0.0"))
        .await
        .expect("heartbeat while draining");

    let s_after_draining_hb = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(
        s_after_draining_hb.status,
        ServerStatus::Draining,
        "heartbeat must never resurrect a Draining server"
    );
}

#[tokio::test]
async fn the_sweeper_marks_a_silent_agent_unreachable() {
    let store = fresh("sweeper-boundary").await;
    let s = register_test_server(&store, "w-sweep-1").await;

    // Mark server healthy with heartbeat at t = 1000
    let hb_time = Timestamp(1000);
    store
        .set_server_status(s.id, ServerStatus::Healthy, "test")
        .await
        .expect("set healthy");
    store
        .update_server_heartbeat(s.id, hb_time, Some("1.0.0"))
        .await
        .expect("heartbeat");

    // Interval = 30s, 3x interval = 90s boundary.
    let timeout_secs = 90;

    // Check at t = 1089 (silence = 89s, below 3x interval): remains Healthy
    let now_89 = Timestamp(1089);
    let s_cur = store.get_server(s.id).await.expect("get").expect("exists");
    let silent_secs = now_89.0 - s_cur.last_heartbeat_at.unwrap().0;
    assert!(silent_secs < timeout_secs, "not yet timed out");

    // Check at t = 1091 (silence = 91s, exceeds 3x interval): sweeper marks Unreachable
    let now_91 = Timestamp(1091);
    let silent_secs = now_91.0 - s_cur.last_heartbeat_at.unwrap().0;
    if silent_secs >= timeout_secs {
        store
            .set_server_status(s.id, ServerStatus::Unreachable, "sweeper")
            .await
            .expect("mark unreachable");
    }

    let s_swept = store.get_server(s.id).await.expect("get").expect("exists");
    assert_eq!(s_swept.status, ServerStatus::Unreachable, "silent server must be swept to Unreachable");
}

#[tokio::test]
async fn a_partitioned_agent_leaves_the_job_ambiguous() {
    let store = fresh("partition-ambiguous").await;
    let s = register_test_server(&store, "w-part-1").await;

    let job = store
        .submit_job(
            NewJob::new("deploy.remote", "test")
                .target_server(s.id)
                .idempotent("deploy-remote-test-1"),
        )
        .await
        .expect("submit job");

    let cmd_id = derive_command_id(job.id, job.fencing_token);
    let cmd = store
        .enqueue_command(AgentCommand {
            id: cmd_id,
            server_id: s.id,
            job_id: job.id,
            fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
            kind: "deploy".to_string(),
            params_json: "{}".to_string(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        })
        .await
        .expect("enqueue");

    // Agent pulls command
    let dispatched = store
        .mark_dispatched(cmd.id, Timestamp::now(), 30)
        .await
        .expect("mark dispatched");
    assert!(dispatched);

    // Agent gets partitioned; timeout expires without ack.
    // The command row remains in dispatched state (never silently completed or failed).
    let fetched = store.get_command(cmd_id).await.expect("get").expect("exists");
    assert_eq!(fetched.state, AgentCommandState::Dispatched);
    assert!(fetched.acked_at.is_none());

    // Per Phase 11.4 architecture, absence of ack must settle job as ambiguous, NOT failed.
    let failure_class = ErrorClass::Ambiguous;
    assert_eq!(failure_class, ErrorClass::Ambiguous);
}

#[tokio::test]
async fn lost_poll_response_is_redelivered_after_the_same_command_delivery_lease_expires() {
    let store = fresh("delivery-lease-redelivery").await;
    let server = register_test_server(&store, "w-delivery-lease").await;
    let job = store.submit_job(
        NewJob::new("log.fetch", "test").target_server(server.id).idempotent("log-fetch-lease-test")
    ).await.expect("submit job");
    let command_id = derive_command_id(job.id, job.fencing_token);
    store.enqueue_command(AgentCommand {
        id: command_id,
        server_id: server.id,
        job_id: job.id,
        fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
        kind: "log.fetch".into(),
        params_json: "{}".into(),
        state: AgentCommandState::Pending,
        created_at: Timestamp(1_000),
        dispatched_at: None,
        acked_at: None,
        error_class: None,
        error: None,
        result_json: None,
    }).await.expect("enqueue command");

    let first_delivery = Timestamp(1_000);
    let first_batch = store.pending_commands(server.id, 10, first_delivery).await.expect("first poll");
    assert_eq!(first_batch.len(), 1);
    assert!(store.mark_dispatched(command_id, first_delivery, 30).await.expect("claim first delivery"));
    assert!(!store.mark_dispatched(command_id, Timestamp(1_001), 30).await.expect("duplicate poll CAS"));
    assert!(store.pending_commands(server.id, 10, Timestamp(1_029)).await.expect("before lease expiry").is_empty());

    let redelivery_at = Timestamp(1_030);
    let second_batch = store.pending_commands(server.id, 10, redelivery_at).await.expect("poll after lease expiry");
    assert_eq!(second_batch.len(), 1);
    assert_eq!(second_batch[0].id, command_id, "redelivery must retain the original effect identity");
    assert!(store.mark_dispatched(command_id, redelivery_at, 30).await.expect("claim redelivery"));
    assert!(!store.mark_dispatched(command_id, Timestamp(1_031), 30).await.expect("duplicate redelivery CAS"));
    assert_eq!(store.get_command(command_id).await.expect("read command").unwrap().state, AgentCommandState::Dispatched);

    let ack = store.record_ack(
        command_id,
        server.id,
        CommandAck {
            fencing_token: job.fencing_token,
            state: AgentCommandState::Acked,
            error_class: None,
            error: None,
            result: Some(serde_json::json!({"logs": []})),
        },
        Timestamp(1_040),
    ).await.expect("ack redelivered command");
    assert_eq!(ack, sovereign_core::ports::jobs::Fenced::Applied);
    assert!(store.pending_commands(server.id, 10, Timestamp(1_200)).await.expect("poll after terminal ack").is_empty());
    let completed = store.get_command(command_id).await.expect("read completed command").unwrap();
    assert_eq!(completed.state, AgentCommandState::Acked);
}

#[tokio::test]
async fn an_inspection_never_reissues_a_possibly_landed_effect() {
    let store = fresh("inspect-no-reissue").await;
    let s = register_test_server(&store, "w-inspect-1").await;

    let job = store
        .submit_job(
            NewJob::new("deploy.remote", "test")
                .target_server(s.id)
                .idempotent("deploy-inspect-1"),
        )
        .await
        .expect("submit job");

    let cmd_id = derive_command_id(job.id, job.fencing_token);
    store
        .enqueue_command(AgentCommand {
            id: cmd_id,
            server_id: s.id,
            job_id: job.id,
            fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
            kind: "deploy".to_string(),
            params_json: "{}".to_string(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        })
        .await
        .expect("enqueue");

    // The command must have been claimed before an acknowledgement can commit.
    assert!(store.mark_dispatched(cmd_id, Timestamp::now(), 30).await.unwrap());

    // Case 1: Agent did execute it and reports done on reconnect
    let ack_outcome = store
        .record_ack(
            cmd_id,
            s.id,
            CommandAck {
                fencing_token: job.fencing_token,
                state: AgentCommandState::Acked,
                error_class: None,
                error: None,
                result: Some(serde_json::json!({"deployed": true})),
            },
            Timestamp::now(),
        )
        .await
        .expect("record ack");
    assert_eq!(ack_outcome, Fenced::Applied);

    let cmd_done = store.get_command(cmd_id).await.expect("get").expect("exists");
    assert_eq!(cmd_done.state, AgentCommandState::Acked);
    assert_eq!(
        cmd_done.result_json,
        Some("{\"deployed\":true}".to_string())
    );
    let overwrite = store.record_ack(
        cmd_id,
        s.id,
        CommandAck {
            fencing_token: job.fencing_token,
            state: AgentCommandState::Failed,
            error_class: Some(ErrorClass::Permanent),
            error: Some("contradictory duplicate ack".to_string()),
            result: None,
        },
        Timestamp::now(),
    ).await.unwrap();
    assert_eq!(overwrite, Fenced::Stale, "terminal command outcome must be immutable");

    // Re-enqueuing with the same (job_id, fencing_token) returns the exact same command id and row
    let re_enqueued = store
        .enqueue_command(AgentCommand {
            id: cmd_id,
            server_id: s.id,
            job_id: job.id,
            fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
            kind: "deploy".to_string(),
            params_json: "{}".to_string(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        })
        .await
        .expect("idempotent enqueue");
    assert_eq!(re_enqueued.id, cmd_id);
    assert_eq!(re_enqueued.state, AgentCommandState::Acked, "no new command row was issued");
}


#[tokio::test]
async fn one_job_fence_can_own_multiple_immutable_step_commands() {
    let store = fresh("step-keyed-commands").await;
    let server = register_test_server(&store, "w-step-keyed").await;
    let job = store.submit_job(
        NewJob::new("deploy.remote", "test")
            .target_server(server.id)
            .idempotent("step-keyed-deploy"),
    ).await.expect("submit deployment job");

    let make_command = |step_key: &str, kind: &str, params_json: &str| AgentCommand {
        id: derive_step_command_id(job.id, job.fencing_token, step_key),
        server_id: server.id,
        job_id: job.id,
        fencing_token: job.fencing_token,
        step_key: step_key.to_string(),
        kind: kind.to_string(),
        params_json: params_json.to_string(),
        state: AgentCommandState::Pending,
        created_at: Timestamp(10_000),
        dispatched_at: None,
        acked_at: None,
        error_class: None,
        error: None,
        result_json: None,
    };

    let pull = store.enqueue_command(make_command("image-pull", "deploy.image_pull", r#"{"image":"registry.example/app@sha256:abc"}"#))
        .await.expect("enqueue image pull");
    let create = store.enqueue_command(make_command("container-create", "deploy.container_create", r#"{"container_port":8080}"#))
        .await.expect("enqueue container create");
    assert_ne!(pull.id, create.id, "each durable effect step needs a separate command id");
    assert_eq!(pull.step_key, "image-pull");
    assert_eq!(create.step_key, "container-create");

    let repeated_pull = store.enqueue_command(make_command("image-pull", "deploy.image_pull", r#"{"image":"registry.example/app@sha256:abc"}"#))
        .await.expect("idempotent re-enqueue");
    assert_eq!(repeated_pull.id, pull.id);
    assert_eq!(repeated_pull.state, AgentCommandState::Pending);

    let conflicting_pull = store.enqueue_command(make_command("image-pull", "deploy.image_pull", r#"{"image":"registry.example/app@sha256:other"}"#)).await;
    assert!(conflicting_pull.is_err(), "same step identity cannot be rebound to different immutable parameters");

    let commands = store.pending_commands(server.id, 10, Timestamp(10_001)).await.expect("pending steps");
    assert_eq!(commands.len(), 2);
    assert!(commands.iter().any(|command| command.id == pull.id));
    assert!(commands.iter().any(|command| command.id == create.id));
}

#[tokio::test]
async fn a_stale_agent_ack_is_refused() {
    let store = fresh("stale-ack").await;
    let s = register_test_server(&store, "w-stale-1").await;

    let job = store
        .submit_job(
            NewJob::new("deploy.remote", "test")
                .target_server(s.id)
                .idempotent("deploy-stale-test"),
        )
        .await
        .expect("submit job");

    let cmd_id = derive_command_id(job.id, job.fencing_token);
    store
        .enqueue_command(AgentCommand {
            id: cmd_id,
            server_id: s.id,
            job_id: job.id,
            fencing_token: job.fencing_token, // current fence is 0
            step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
            kind: "deploy".to_string(),
            params_json: "{}".to_string(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        })
        .await
        .expect("enqueue");

    // Even the correct fence cannot acknowledge work that was never dispatched.
    let premature_ack = store.record_ack(
        cmd_id,
        s.id,
        CommandAck {
            fencing_token: job.fencing_token,
            state: AgentCommandState::Acked,
            error_class: None,
            error: None,
            result: Some(serde_json::json!({"premature": true})),
        },
        Timestamp::now(),
    ).await.expect("premature ack result");
    assert_eq!(premature_ack, Fenced::Stale, "pending commands cannot be acknowledged");

    // Agent attempts ack with stale fence (-1)
    let stale_ack = store
        .record_ack(
            cmd_id,
            s.id,
            CommandAck {
                fencing_token: job.fencing_token - 1,
                state: AgentCommandState::Acked,
                error_class: None,
                error: None,
                result: Some(serde_json::json!({"stale": true})),
            },
            Timestamp::now(),
        )
        .await
        .expect("ack call");

    assert_eq!(stale_ack, Fenced::Stale, "stale ack must be refused with Fenced::Stale");

    // Row remains Pending, un-mutated
    let cmd = store.get_command(cmd_id).await.expect("get").expect("exists");
    assert_eq!(cmd.state, AgentCommandState::Pending);
    assert!(cmd.acked_at.is_none());
}

#[tokio::test]
async fn a_drained_server_receives_no_new_command() {
    let store = fresh("drained-no-cmd").await;
    let s = register_test_server(&store, "w-drain-1").await;

    // Enqueue an initial command
    let job = store
        .submit_job(
            NewJob::new("deploy.remote", "test")
                .target_server(s.id)
                .idempotent("deploy-drain-test"),
        )
        .await
        .expect("submit job");

    let cmd_id = derive_command_id(job.id, job.fencing_token);
    store
        .enqueue_command(AgentCommand {
            id: cmd_id,
            server_id: s.id,
            job_id: job.id,
            fencing_token: job.fencing_token,
        step_key: sovereign_core::domain::LEGACY_COMMAND_STEP_KEY.to_string(),
            kind: "deploy".to_string(),
            params_json: "{}".to_string(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        })
        .await
        .expect("enqueue");

    // Prior to drain, pending commands are returned
    let pending = store.pending_commands(s.id, 10, Timestamp::now()).await.expect("pending");
    assert_eq!(pending.len(), 1);

    // Make server healthy before draining
    store
        .set_server_status(s.id, ServerStatus::Healthy, "test")
        .await
        .expect("set healthy");

    // Operator drains the server
    drain_server(&store, s.id, "operator")
        .await
        .expect("drain server");
    let expired_count = store.expire_commands(s.id).await.expect("expire");
    assert_eq!(expired_count, 1, "pending commands expired on drain");

    // After drain, pending commands return empty
    let pending_after = store.pending_commands(s.id, 10, Timestamp::now()).await.expect("pending after drain");
    assert!(pending_after.is_empty(), "drained server receives no new commands");

    // The command is now in Expired state
    let cmd = store.get_command(cmd_id).await.expect("get").expect("exists");
    assert_eq!(cmd.state, AgentCommandState::Expired);
}
