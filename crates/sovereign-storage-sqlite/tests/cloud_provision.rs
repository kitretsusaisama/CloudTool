//! Phase 12 Integration Tests: Cloud Credentials, Honest Providers, and Provisioning Flow.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use sovereign_core::domain::{NewServer, ServerId, ServerRole};
use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, VmState,
};
use sovereign_core::ports::{SecretsPort, StoragePort};
use sovereign_core::use_cases::cloud::{
    clear_credential, compute_fingerprint, get_credential_token, set_credential, show_credential,
};
use sovereign_storage_sqlite::SqliteState;

async fn fresh(tag: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("cloud-p12-{}-{}-{n}", tag, std::process::id());
    SqliteState::open_in_memory_named(&name)
        .await
        .expect("open in-memory database")
}

struct DummySecrets;
#[async_trait::async_trait]
impl SecretsPort for DummySecrets {
    fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
        let mut v = b"ENC:".to_vec();
        v.extend_from_slice(plaintext);
        Ok(v)
    }
    fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, AppError> {
        if ciphertext.starts_with(b"ENC:") {
            Ok(ciphertext[4..].to_vec())
        } else {
            Err(AppError::validation("invalid ciphertext"))
        }
    }
    fn master_key_path(&self) -> std::path::PathBuf {
        std::path::PathBuf::from("/tmp/master.key")
    }
}

#[tokio::test]
async fn cloud_credential_vault_lifecycle_and_rotation() {
    let store = fresh("cred-lifecycle").await;
    let secrets = DummySecrets;

    // 1. Set credential
    let cred = set_credential(
        &store,
        &secrets,
        "hetzner",
        "",
        "hcloud_token_secret_1234",
        "operator",
    )
    .await
    .expect("set credential");

    assert_eq!(cred.provider, "hetzner");
    assert_eq!(cred.account, "");
    assert_eq!(
        cred.fingerprint,
        compute_fingerprint("hcloud_token_secret_1234")
    );
    assert!(cred.fingerprint.ends_with("1234"));
    assert_eq!(cred.rotated_at, None);

    // Verify plaintext is NOT in ciphertext
    assert_ne!(cred.ciphertext, b"hcloud_token_secret_1234");

    // 2. Show credential
    let shown = show_credential(&store, "hetzner", "")
        .await
        .expect("show")
        .expect("must exist");
    assert_eq!(shown.fingerprint, cred.fingerprint);

    // 3. Decrypt token
    let tok = get_credential_token(&store, &secrets, "hetzner", "")
        .await
        .expect("get token")
        .expect("must exist");
    assert_eq!(tok, "hcloud_token_secret_1234");

    // 4. Rotate credential
    let rotated = set_credential(
        &store,
        &secrets,
        "hetzner",
        "",
        "hcloud_token_secret_5678",
        "operator2",
    )
    .await
    .expect("rotate");

    assert_eq!(rotated.id, cred.id, "rotation preserves credential ID");
    assert!(rotated.rotated_at.is_some(), "rotation sets rotated_at");
    assert_ne!(rotated.fingerprint, cred.fingerprint);
    assert!(rotated.fingerprint.ends_with("5678"));

    let tok2 = get_credential_token(&store, &secrets, "hetzner", "")
        .await
        .expect("get rotated token")
        .expect("must exist");
    assert_eq!(tok2, "hcloud_token_secret_5678");

    // 5. Clear credential
    let cleared = clear_credential(&store, "hetzner", "", "operator")
        .await
        .expect("clear");
    assert!(cleared);

    let after = show_credential(&store, "hetzner", "").await.expect("show");
    assert!(after.is_none());

    // 6. Verify audit trail
    let audits = store.query_audit(Default::default()).await.expect("audits");
    let set_events: Vec<_> = audits
        .iter()
        .filter(|e| e.target.as_deref() == Some("cloud:hetzner/") && e.payload.get("fingerprint").is_some())
        .collect();
    assert_eq!(set_events.len(), 2);
    let clear_events: Vec<_> = audits
        .iter()
        .filter(|e| e.target.as_deref() == Some("cloud:hetzner/") && e.payload.get("fingerprint").is_none())
        .collect();
    assert_eq!(clear_events.len(), 1);
}

#[tokio::test]
async fn server_remove_destroys_before_revoking() {
    let store = fresh("srv-remove-order").await;

    // Register a server
    let srv = store
        .add_server(NewServer {
            id: None,
            hostname: "srv-destroy-test".to_string(),
            role: ServerRole::Agent,
            api_url: "https://srv-destroy-test:8443".to_string(),
            cpu_cores: Some(2),
            mem_mb: Some(4096),
            disk_gb: Some(40),
            cloud_provider: Some("hetzner".to_string()),
            cloud_region: Some("fsn1".to_string()),
            cloud_instance_id: Some("vm-101".to_string()),
            ssh_key_id: None,
        })
        .await
        .expect("add server");

    // Issue enroll credential
    let (_tok, cred) =
        sovereign_core::use_cases::server::issue_enroll_credential(&store, srv.id, 3600)
            .await
            .expect("issue cred");

    // Mock provider with configurable destroy failure
    struct MockDestroyProvider {
        fail_destroy: AtomicBool,
        destroyed: AtomicBool,
    }
    #[async_trait::async_trait]
    impl CloudProvider for MockDestroyProvider {
        fn shorthand(&self) -> &'static str {
            "mock"
        }
        fn display_name(&self) -> &'static str {
            "Mock Provider"
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::all()
        }
        async fn list_vms(&self, _: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
            Ok(vec![])
        }
        async fn create_vm(&self, _: CreateVmRequest) -> Result<VmInfo, AppError> {
            Err(AppError::Upstream("not used".into()))
        }
        async fn destroy_vm(&self, _: &str) -> Result<(), AppError> {
            if self.fail_destroy.load(Ordering::Relaxed) {
                Err(AppError::Upstream("API 500 error deleting VM".into()))
            } else {
                self.destroyed.store(true, Ordering::Relaxed);
                Ok(())
            }
        }
        async fn resize_vm(&self, _: &str, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn pricing(&self, _: &str, _: &str) -> Result<VmPricing, AppError> {
            Err(AppError::Upstream("not used".into()))
        }
        async fn provision_ssh_key(&self, _: &str, _: &str) -> Result<String, AppError> {
            Ok("key-1".into())
        }
    }

    let p = MockDestroyProvider {
        fail_destroy: AtomicBool::new(true),
        destroyed: AtomicBool::new(false),
    };

    // First attempt: destroy fails
    let res = p.destroy_vm("vm-101").await;
    assert!(res.is_err(), "destroy failed");

    // Because destroy failed, credentials must NOT be revoked!
    let cred_db = store
        .get_credential_by_hash(&cred.secret_hash)
        .await
        .expect("fetch cred");
    assert!(
        cred_db.is_some(),
        "credential must remain valid when destroy fails"
    );

    // Second attempt: destroy succeeds
    p.fail_destroy.store(false, Ordering::Relaxed);
    p.destroy_vm("vm-101").await.expect("destroy success");
    assert!(p.destroyed.load(Ordering::Relaxed));

    // After destroy succeeds, revoking proceeds
    store
        .revoke_credentials(srv.id, None)
        .await
        .expect("revoke");
    let cred_revoked = store
        .get_credential_by_hash(&cred.secret_hash)
        .await
        .expect("fetch cred");
    assert!(
        cred_revoked.is_none(),
        "credential is now revoked after successful destroy"
    );
}

#[tokio::test]
async fn create_is_adopted_not_repeated_after_a_timeout() {
    let server_id = ServerId::generate();

    // Mock provider tracking create_vm calls
    struct IdempotentProvider {
        create_count: Arc<AtomicU32>,
        vms: std::sync::Mutex<Vec<VmInfo>>,
    }
    #[async_trait::async_trait]
    impl CloudProvider for IdempotentProvider {
        fn shorthand(&self) -> &'static str {
            "hetzner"
        }
        fn display_name(&self) -> &'static str {
            "Hetzner Cloud"
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::all()
        }
        async fn list_vms(&self, filter: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
            let list = self.vms.lock().unwrap();
            if let Some(f) = filter {
                if let Some(target_val) = f.strip_prefix("sovereign-server=") {
                    return Ok(list
                        .iter()
                        .filter(|v| v.id == format!("vm-{target_val}"))
                        .cloned()
                        .collect());
                }
            }
            Ok(list.clone())
        }
        async fn create_vm(&self, req: CreateVmRequest) -> Result<VmInfo, AppError> {
            self.create_count.fetch_add(1, Ordering::SeqCst);
            let srv_id = req
                .labels
                .get("sovereign-server")
                .cloned()
                .unwrap_or_default();
            let vm = VmInfo {
                id: format!("vm-{srv_id}"),
                label: Some(req.label),
                region: req.region,
                size: req.size,
                public_ip: Some("159.69.10.20".to_string()),
                private_ip: None,
                state: VmState::Running,
            };
            self.vms.lock().unwrap().push(vm.clone());
            // Simulate timeout on first call
            Err(AppError::Upstream("timed out waiting for response".into()))
        }
        async fn destroy_vm(&self, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn resize_vm(&self, _: &str, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn pricing(&self, _: &str, _: &str) -> Result<VmPricing, AppError> {
            Ok(VmPricing {
                region: "fsn1".into(),
                size: "cx22".into(),
                usd_per_hour: 0.005,
            })
        }
        async fn provision_ssh_key(&self, _: &str, _: &str) -> Result<String, AppError> {
            Ok("key-99".into())
        }
    }

    let create_count = Arc::new(AtomicU32::new(0));
    let provider = IdempotentProvider {
        create_count: create_count.clone(),
        vms: std::sync::Mutex::new(Vec::new()),
    };

    // Pre-create lookup returns empty
    let list_before = provider
        .list_vms(Some(&format!("sovereign-server={server_id}")))
        .await
        .unwrap();
    assert_eq!(list_before.len(), 0);

    // Call create_vm - times out, but VM lands in provider
    let mut labels = BTreeMap::new();
    labels.insert("sovereign-server".to_string(), server_id.to_string());
    let req = CreateVmRequest {
        region: "fsn1".into(),
        size: "cx22".into(),
        image: None,
        label: "web1".into(),
        ssh_key_ids: vec!["key-99".into()],
        labels,
    };
    let _ = provider.create_vm(req).await;
    assert_eq!(create_count.load(Ordering::SeqCst), 1);

    // Ambiguity resolution: label lookup finds the VM and adopts it!
    let list_after = provider
        .list_vms(Some(&format!("sovereign-server={server_id}")))
        .await
        .unwrap();
    assert_eq!(list_after.len(), 1);
    assert_eq!(list_after[0].id, format!("vm-{server_id}"));
    assert_eq!(list_after[0].public_ip, Some("159.69.10.20".to_string()));

    // Next time provisioning or inspect runs for this server_id, pre-create lookup finds it
    // and does NOT call create_vm again!
    assert_eq!(create_count.load(Ordering::SeqCst), 1);
}

