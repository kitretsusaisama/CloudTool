use sovereign_core::domain::{
    AppEnv, AppKind, DeployStep, DeploymentEvent, DeploymentStatus, ErrorClass, FailureCode,
    FailureReport, NewApp, NewDeployment, NewDomain, NewJob, PreviewEnvironment, PreviewPolicy, PreviewSource,
    PreviewStatus, Strategy, Timestamp,
};
use sovereign_core::ports::jobs::JobPort;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

async fn fresh() -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    SqliteState::open_in_memory_named(&format!("test-preview-{pid}-{n}"))
        .await
        .expect("open in-memory")
}

fn sample_app(name: &str) -> NewApp {
    NewApp {
        name: name.to_string(),
        owner: "user:alice".to_string(),
        env: AppEnv::Dev,
        git_repo: Some("owner/repo".into()),
        image_ref: None,
        config_yaml: "kind: app\n".into(),
        health_path: Some("/healthz".into()),
        kind: AppKind::Primary,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_app_kind_filtering_and_shadow_isolation() {
    let s = fresh().await;

    // Create a primary app
    let primary = s
        .create_app(sample_app("primary-app"), "user:alice")
        .await
        .expect("create primary app");
    assert_eq!(primary.kind, AppKind::Primary);

    // Create a preview app
    let mut preview_req = sample_app("primary-app-pr-42");
    preview_req.kind = AppKind::Preview;
    let preview = s
        .create_app(preview_req, "user:alice")
        .await
        .expect("create preview app");
    assert_eq!(preview.kind, AppKind::Preview);

    // list_apps must only return primary apps by default
    let default_apps = s.list_apps(None).await.expect("list_apps");
    assert_eq!(default_apps.len(), 1);
    assert_eq!(default_apps[0].id, primary.id);

    // list_apps_by_kind can list Preview apps
    let preview_apps = s.list_apps_by_kind(AppKind::Preview).await.expect("list_apps_by_kind");
    assert_eq!(preview_apps.len(), 1);
    assert_eq!(preview_apps[0].id, preview.id);
}

#[tokio::test]
async fn test_preview_policy_storage() {
    let s = fresh().await;

    let app = s
        .create_app(sample_app("web-app"), "user:alice")
        .await
        .expect("create app");

    // Initially no policy
    let policy = s.get_preview_policy(app.id).await.expect("get_preview_policy");
    assert!(policy.is_none());

    // Set policy
    let now = Timestamp::now();
    let new_policy = PreviewPolicy {
        app_id: app.id,
        enabled: true,
        domain_suffix: "previews.example.com".into(),
        ttl_hours: 48,
        max_live: 3,
        with_secrets: false,
        updated_at: now,
    };
    s.set_preview_policy(&new_policy).await.expect("set_preview_policy");

    // Read back
    let fetched = s.get_preview_policy(app.id).await.expect("get_preview_policy").expect("found");
    assert!(fetched.enabled);
    assert_eq!(fetched.domain_suffix, "previews.example.com");
    assert_eq!(fetched.ttl_hours, 48);
    assert_eq!(fetched.max_live, 3);
    assert!(!fetched.with_secrets);

    // Disable policy
    let mut disabled = fetched;
    disabled.enabled = false;
    s.set_preview_policy(&disabled).await.expect("disable policy");
    let after_disable = s.get_preview_policy(app.id).await.expect("get_preview_policy").unwrap();
    assert!(!after_disable.enabled);
}

#[tokio::test]
async fn test_preview_environment_lifecycle_and_expiry() {
    let s = fresh().await;

    let app = s
        .create_app(sample_app("svc"), "user:alice")
        .await
        .expect("create app");

    let now = Timestamp::now();
    let exp = Timestamp::now_plus(3600);
    s.set_preview_policy(&PreviewPolicy {
        app_id: app.id,
        enabled: true,
        domain_suffix: "previews.example.com".into(),
        max_live: 20,
        ttl_hours: 72,
        with_secrets: false,
        updated_at: now,
    }).await.expect("preview policy for create");

    let prev = PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::new(),
        base_app_id: app.id,
        shadow_app_id: None,
        source: PreviewSource::Webhook,
        repo: Some("org/svc".into()),
        pr_number: Some(101),
        branch: "feat-auth".into(),
        commit_sha: Some("abc1234".into()),
        built_commit_sha: None,
        hostname: "svc-pr-101.previews.example.com".into(),
        status: PreviewStatus::Pending,
        image_ref: None,
        url: None,
        job_id: None,
        created_at: now,
        updated_at: now,
        expires_at: Some(exp),
        with_secrets: true,
        failure: None,
    };

    s.create_preview(&prev).await.expect("create_preview");

    // Fetch by id
    let fetched = s.get_preview(prev.id).await.expect("get_preview").expect("found");
    assert_eq!(fetched.hostname, "svc-pr-101.previews.example.com");
    assert_eq!(fetched.status, PreviewStatus::Pending);
    assert!(fetched.with_secrets, "per-preview consent must round-trip independently of policy");

    // Fetch by hostname
    let by_host = s.get_preview_by_hostname("svc-pr-101.previews.example.com")
        .await
        .expect("get_preview_by_hostname")
        .expect("found");
    assert_eq!(by_host.id, prev.id);

    // Find open preview by branch
    let open = s.find_open_preview(app.id, "feat-auth").await.expect("find_open").expect("found");
    assert_eq!(open.id, prev.id);

    // List previews for app
    let list = s.list_previews(app.id).await.expect("list_previews");
    assert_eq!(list.len(), 1);

    // Create a job to link
    let job = s.submit_job(NewJob::new("preview.up", "system")).await.expect("submit job");

    // Update status to Live
    s.update_preview_status(
        prev.id,
        PreviewStatus::Live,
        None,
        Some("registry/svc:abc1234"),
        Some("https://svc-pr-101.previews.example.com"),
        Some(job.id),
        now,
    )
    .await
    .expect("update_preview_status");

    let live = s.get_preview(prev.id).await.expect("get_preview").unwrap();
    assert_eq!(live.status, PreviewStatus::Live);
    assert_eq!(live.image_ref.as_deref(), Some("registry/svc:abc1234"));
    assert_eq!(live.url.as_deref(), Some("https://svc-pr-101.previews.example.com"));
    assert_eq!(live.job_id, Some(job.id));

    // Check expired previews:
    // With now < exp: not expired
    let expired_now = s.list_expired_previews(now).await.expect("list_expired");
    assert_eq!(expired_now.len(), 0);

    // With future timestamp > exp: expired
    let future = Timestamp::now_plus(7200);
    let expired_future = s.list_expired_previews(future).await.expect("list_expired");
    assert_eq!(expired_future.len(), 1);
    assert_eq!(expired_future[0].id, prev.id);

    // A retry clears stale structured failure data only when it re-enters
    // a non-terminal lifecycle state.
    let report = FailureReport::new(
        DeployStep::Built,
        FailureCode::BuildFailed,
        ErrorClass::Retryable,
        "builder temporarily unavailable",
    );
    s.set_preview_failure(prev.id, &report, future).await.expect("persist preview failure");
    let failed = s.get_preview(prev.id).await.expect("read failed preview").unwrap();
    assert_eq!(failed.status, PreviewStatus::Failed);
    assert_eq!(failed.failure, Some(report));
    s.update_preview_status(prev.id, PreviewStatus::Pending, None, None, None, Some(job.id), future + Timestamp(1))
        .await.expect("reset preview for retry");
    let retried = s.get_preview(prev.id).await.expect("read retried preview").unwrap();
    assert_eq!(retried.status, PreviewStatus::Pending);
    assert!(retried.failure.is_none());
}

#[tokio::test]
async fn test_deployment_failure_report_persistence() {
    let s = fresh().await;

    let app = s
        .create_app(sample_app("failing-app"), "user:alice")
        .await
        .expect("create app");

    let report = FailureReport::new(
        DeployStep::Healthy,
        FailureCode::HealthTimeout,
        ErrorClass::Retryable,
        "health check failed after 30s",
    )
    .with_hint("check application startup logs")
    .with_upstream("connection refused on port 8080");

    let job = s.submit_job(NewJob::new("deploy", "user:alice")).await.expect("submit job");

    let deployment = s
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: "app:v1".into(),
                strategy: Strategy::BlueGreen,
                triggered_by: "user:alice".into(),
                risk_score: None,
                job_id: Some(job.id),
            },
            "user:alice",
        )
        .await
        .expect("begin_deployment");

    assert_eq!(deployment.job_id, Some(job.id));

    // Transition to Failed with structured failure report
    let failed = s
        .transition_deployment(
            deployment.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some("health check failed after 30s".into()),
                failure: Some(report.clone()),
                actor: "user:alice".into(),
            },
            "user:alice",
        )
        .await
        .expect("transition to failed");

    assert_eq!(failed.status, DeploymentStatus::Failed);
    assert_eq!(failed.job_id, Some(job.id));
    assert_eq!(failed.failure, Some(report.clone()));

    // Fetch deployment and verify round-trip
    let fetched = s
        .get_deployment(deployment.id)
        .await
        .expect("get_deployment")
        .expect("found");
    assert_eq!(fetched.job_id, Some(job.id));
    let fetched_failure = fetched.failure.expect("failure report present");
    assert_eq!(fetched_failure.code, FailureCode::HealthTimeout);
    assert_eq!(fetched_failure.step, DeployStep::Healthy);
    assert_eq!(fetched_failure.message, "health check failed after 30s");
    assert_eq!(fetched_failure.hint.as_deref(), Some("check application startup logs"));
    assert_eq!(fetched_failure.upstream.as_deref(), Some("connection refused on port 8080"));
}


#[tokio::test]
async fn test_preview_capacity_is_enforced_atomically_and_live_requires_ttl() {
    let s = fresh().await;
    let app = s.create_app(sample_app("preview-cap"), "user:alice").await.unwrap();
    let now = Timestamp::now();
    s.set_preview_policy(&PreviewPolicy {
        app_id: app.id,
        enabled: true,
        domain_suffix: "previews.example.com".into(),
        max_live: 1,
        ttl_hours: 24,
        with_secrets: false,
        updated_at: now,
    }).await.unwrap();
    let make_preview = |branch: &str, expires_at: Option<Timestamp>| PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::generate(),
        base_app_id: app.id,
        shadow_app_id: None,
        source: PreviewSource::Cli,
        repo: None,
        pr_number: None,
        branch: branch.into(),
        commit_sha: None,
        built_commit_sha: None,
        hostname: format!("{branch}.previews.example.com"),
        status: PreviewStatus::Pending,
        image_ref: None,
        url: None,
        job_id: None,
        created_at: now,
        updated_at: now,
        expires_at,
        with_secrets: false,
        failure: None,
    };
    let first = make_preview("first", Some(now + Timestamp(3600)));
    s.create_preview(&first).await.unwrap();
    let second = make_preview("second", Some(now + Timestamp(3600)));
    let error = s.create_preview(&second).await.expect_err("capacity must not be exceeded");
    assert!(error.to_string().contains("max_live") || error.to_string().contains("capacity"));

    // A failed preview can retain a shadow for diagnostics; it still consumes
    // a slot until it is reaped/destroyed.
    s.set_preview_failure(
        first.id,
        &FailureReport::new(DeployStep::Built, FailureCode::Unknown, ErrorClass::Permanent, "build failed"),
        now,
    ).await.unwrap();
    let after_failure = s.create_preview(&second).await.expect_err("failed preview still consumes capacity");
    assert!(after_failure.to_string().contains("max_live") || after_failure.to_string().contains("capacity"));

    let no_expiry = make_preview("no-expiry", None);
    let error = s.create_preview(&no_expiry).await.expect_err("live preview without TTL must be rejected");
    assert!(error.to_string().contains("expires_at"));
}

#[tokio::test]
async fn test_preview_build_checkpoint_is_compare_and_set() {
    let s = fresh().await;
    let app = s.create_app(sample_app("preview-build-cas"), "user:alice").await.unwrap();
    let now = Timestamp::now();
    s.set_preview_policy(&PreviewPolicy {
        app_id: app.id,
        enabled: true,
        domain_suffix: "previews.example.com".into(),
        max_live: 3,
        ttl_hours: 24,
        with_secrets: false,
        updated_at: now,
    }).await.unwrap();

    let preview = PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::new(),
        base_app_id: app.id,
        shadow_app_id: None,
        source: PreviewSource::Cli,
        repo: None,
        pr_number: None,
        branch: "feature-build".into(),
        commit_sha: Some("abc1234".into()),
        built_commit_sha: None,
        hostname: "feature-build.previews.example.com".into(),
        status: PreviewStatus::Pending,
        image_ref: None,
        url: None,
        job_id: None,
        created_at: now,
        updated_at: now,
        expires_at: Some(now + Timestamp(3600)),
        with_secrets: false,
        failure: None,
    };
    s.create_preview(&preview).await.unwrap();

    let first_ref = "registry.example.test/preview@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    s.set_preview_build(preview.id, Some("abc1234"), "abc1234", first_ref, now).await.unwrap();
    let built = s.get_preview(preview.id).await.unwrap().unwrap();
    assert_eq!(built.commit_sha.as_deref(), Some("abc1234"));
    assert_eq!(built.built_commit_sha.as_deref(), Some("abc1234"));
    assert_eq!(built.image_ref.as_deref(), Some(first_ref));

    // A synchronize changes the desired revision while the first build may
    // still be running. The stale build must not overwrite that new target.
    s.update_preview_commit(preview.id, Some("def5678"), None, now).await.unwrap();
    let stale = s.set_preview_build(preview.id, Some("abc1234"), "abc1234", first_ref, now)
        .await.expect_err("a build for the old commit must lose the compare-and-set");
    assert!(stale.to_string().contains("preview_revision"));
    let after_stale = s.get_preview(preview.id).await.unwrap().unwrap();
    assert_eq!(after_stale.commit_sha.as_deref(), Some("def5678"));
    assert_eq!(after_stale.built_commit_sha.as_deref(), Some("abc1234"));

    let second_ref = "registry.example.test/preview@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    s.set_preview_build(preview.id, Some("def5678"), "def5678", second_ref, now).await.unwrap();
    let rebuilt = s.get_preview(preview.id).await.unwrap().unwrap();
    assert_eq!(rebuilt.commit_sha.as_deref(), Some("def5678"));
    assert_eq!(rebuilt.built_commit_sha.as_deref(), Some("def5678"));
    assert_eq!(rebuilt.image_ref.as_deref(), Some(second_ref));

    let mut shadow_request = sample_app("preview-build-cas-shadow");
    shadow_request.kind = AppKind::Preview;
    let shadow = s.create_app(shadow_request, "system:preview").await.unwrap();
    s.mark_preview_live(
        preview.id,
        Some("def5678"),
        shadow.id,
        second_ref,
        "https://feature-build.previews.example.com",
        None,
        now,
        now + Timestamp(3600),
    ).await.expect("only the exact built revision can become live");
    assert_eq!(s.get_preview(preview.id).await.unwrap().unwrap().status, PreviewStatus::Live);

    // A synchronize can supersede a live revision. The stale live publisher
    // must then lose the CAS, even if its original image still exists.
    s.update_preview_revision(preview.id, "fedcba9", now + Timestamp(7200), now)
        .await.expect("live preview accepts a new desired revision");
    let stale_live = s.mark_preview_live(
        preview.id,
        Some("def5678"),
        shadow.id,
        second_ref,
        "https://feature-build.previews.example.com",
        None,
        now,
        now + Timestamp(3600),
    ).await.expect_err("stale image cannot republish after synchronize");
    assert!(stale_live.to_string().contains("preview_revision"));
    let after_stale_live = s.get_preview(preview.id).await.unwrap().unwrap();
    assert_eq!(after_stale_live.status, PreviewStatus::Pending);
    assert_eq!(after_stale_live.commit_sha.as_deref(), Some("fedcba9"));
}

#[tokio::test]
async fn test_preview_teardown_transition_cannot_be_reversed_by_sync_or_build() {
    let s = fresh().await;
    let app = s.create_app(sample_app("preview-teardown-wins"), "user:alice").await.unwrap();
    let now = Timestamp::now();
    s.set_preview_policy(&PreviewPolicy {
        app_id: app.id, enabled: true, domain_suffix: "previews.example.com".into(),
        max_live: 2, ttl_hours: 24, with_secrets: false, updated_at: now,
    }).await.unwrap();
    let preview = PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::new(), base_app_id: app.id, shadow_app_id: None,
        source: PreviewSource::Webhook, repo: None, pr_number: Some(77), branch: "feature-close".into(),
        commit_sha: Some("abc1234".into()), built_commit_sha: None,
        hostname: "pr-77.previews.example.com".into(), status: PreviewStatus::Pending,
        image_ref: None, url: None, job_id: None, created_at: now, updated_at: now,
        expires_at: Some(now + Timestamp(3600)), with_secrets: false, failure: None,
    };
    s.create_preview(&preview).await.unwrap();
    s.update_preview_status(preview.id, PreviewStatus::Destroying, None, None, None, None, now).await.unwrap();

    let revision = s.update_preview_revision(preview.id, "def5678", now + Timestamp(7200), now)
        .await.expect_err("synchronize cannot revive a closing preview");
    assert!(revision.to_string().contains("preview_lifecycle"));
    let legacy_revision = s.update_preview_commit(preview.id, Some("def5678"), None, now)
        .await.expect_err("legacy commit mutation cannot bypass teardown fence");
    assert!(legacy_revision.to_string().contains("preview_lifecycle"));
    let status = s.update_preview_status(preview.id, PreviewStatus::Pending, None, None, None, None, now)
        .await.expect_err("ordinary status update cannot revive teardown");
    assert!(status.to_string().contains("preview_lifecycle"));
    let build = s.set_preview_build(preview.id, Some("abc1234"), "abc1234", "registry.test/image@sha256:deadbeef", now)
        .await.expect_err("late build cannot move destroying preview back to building");
    assert!(build.to_string().contains("preview_revision"));

    let current = s.get_preview(preview.id).await.unwrap().unwrap();
    assert_eq!(current.status, PreviewStatus::Destroying);
    assert_eq!(current.commit_sha.as_deref(), Some("abc1234"));

    // The teardown worker may complete the terminal transition, but a late
    // caller must not move a destroyed preview back to Destroying/Pending.
    s.update_preview_status(preview.id, PreviewStatus::Destroyed, None, None, None, None, now)
        .await.expect("destroying -> destroyed is allowed");
    let reverse = s.update_preview_status(preview.id, PreviewStatus::Destroying, None, None, None, None, now)
        .await.expect_err("destroyed is terminal");
    assert!(reverse.to_string().contains("preview_lifecycle"));
    assert_eq!(s.get_preview(preview.id).await.unwrap().unwrap().status, PreviewStatus::Destroyed);
}

#[tokio::test]
async fn test_preview_domain_inherits_verified_wildcard_without_token() {
    let s = fresh().await;
    let base = s.create_app(sample_app("domain-base"), "user:alice").await.unwrap();
    let mut shadow_request = sample_app("domain-base-pr-one");
    shadow_request.kind = AppKind::Preview;
    let shadow = s.create_app(shadow_request, "system:preview").await.unwrap();
    let now = Timestamp::now();
    s.set_preview_policy(&PreviewPolicy {
        app_id: base.id, enabled: true, domain_suffix: "previews.example.com".into(),
        max_live: 2, ttl_hours: 24, with_secrets: false, updated_at: now,
    }).await.unwrap();
    let preview = PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::generate(), base_app_id: base.id,
        shadow_app_id: Some(shadow.id), source: PreviewSource::Cli, repo: None,
        pr_number: None, branch: "feature-domain".into(), commit_sha: None,
        built_commit_sha: None, hostname: "one.previews.example.com".into(),
        status: PreviewStatus::Pending, image_ref: None, url: None, job_id: None,
        created_at: now, updated_at: now, expires_at: Some(now + Timestamp(3600)),
        with_secrets: false, failure: None,
    };
    s.create_preview(&preview).await.unwrap();
    s.add_domain(NewDomain::new(base.id, "*.previews.example.com"), "user:alice").await.unwrap();
    s.verify_domain("*.previews.example.com", "manual", "user:alice").await.unwrap();

    let child = s.add_preview_domain_from_wildcard(
        base.id,
        shadow.id,
        "one.previews.example.com",
        "previews.example.com",
        "system:preview",
    ).await.unwrap();
    assert_eq!(child.app_id, shadow.id);
    assert!(child.is_verified());
    assert_eq!(child.verification_token, None);
    assert_eq!(child.verification_method.as_deref(), Some("wildcard-inherited"));
}


#[tokio::test]
async fn test_preview_domain_insert_is_fenced_by_teardown_state() {
    let s = fresh().await;
    let base = s.create_app(sample_app("domain-close-base"), "user:alice").await.unwrap();
    let mut shadow_request = sample_app("domain-close-base-pr-one");
    shadow_request.kind = AppKind::Preview;
    let shadow = s.create_app(shadow_request, "system:preview").await.unwrap();
    let now = Timestamp::now();
    s.set_preview_policy(&PreviewPolicy {
        app_id: base.id, enabled: true, domain_suffix: "previews.example.com".into(),
        max_live: 2, ttl_hours: 24, with_secrets: false, updated_at: now,
    }).await.unwrap();
    let preview = PreviewEnvironment {
        id: sovereign_core::domain::PreviewId::generate(), base_app_id: base.id,
        shadow_app_id: Some(shadow.id), source: PreviewSource::Webhook, repo: Some("org/domain-close-base".into()),
        pr_number: Some(91), branch: "feature-close-domain".into(), commit_sha: Some("abc1234".into()),
        built_commit_sha: None, hostname: "pr-91.previews.example.com".into(),
        status: PreviewStatus::Pending, image_ref: None, url: None, job_id: None,
        created_at: now, updated_at: now, expires_at: Some(now + Timestamp(3600)),
        with_secrets: false, failure: None,
    };
    s.create_preview(&preview).await.unwrap();
    s.add_domain(NewDomain::new(base.id, "*.previews.example.com"), "user:alice").await.unwrap();
    s.verify_domain("*.previews.example.com", "manual", "user:alice").await.unwrap();
    s.update_preview_status(preview.id, PreviewStatus::Destroying, Some(shadow.id), None, None, None, now)
        .await.unwrap();

    let error = s.add_preview_domain_from_wildcard(
        base.id, shadow.id, "pr-91.previews.example.com", "previews.example.com", "system:preview",
    ).await.expect_err("closing preview must not acquire a route");
    assert!(error.to_string().contains("preview is destroying or destroyed"));
    assert!(s.get_domain_by_hostname("pr-91.previews.example.com").await.unwrap().is_none());
}
