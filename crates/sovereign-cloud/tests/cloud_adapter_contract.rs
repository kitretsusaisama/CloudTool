use std::collections::BTreeMap;
use std::sync::Arc;

use sovereign_cloud::bare::BareProvider;
use sovereign_cloud::hetzner::HetznerProvider;
use sovereign_cloud::ProviderRegistry;
use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmState,
};
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn a_stub_fails_every_method() {
    let registry = ProviderRegistry::with_defaults();
    let stubs = ["aws", "azure", "gcp", "do", "oracle", "linode"];

    for name in stubs {
        let provider = registry
            .for_shorthand(name)
            .unwrap_or_else(|| panic!("stub {name} should be registered under full features"));

        assert_eq!(
            provider.capabilities(),
            ProviderCapabilities::none(),
            "stub {name} capabilities must be none"
        );
        assert!(
            !provider.is_implemented(),
            "stub {name} must not be marked implemented"
        );

        let req = CreateVmRequest {
            region: "reg".to_string(),
            size: "sz".to_string(),
            image: None,
            label: "lbl".to_string(),
            ssh_key_ids: vec![],
            labels: BTreeMap::new(),
        };

        // All methods must return Upstream
        match provider.list_vms(None).await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.list_vms, got {other:?}"),
        }

        match provider.create_vm(req).await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.create_vm, got {other:?}"),
        }

        match provider.destroy_vm("test-id").await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.destroy_vm, got {other:?}"),
        }

        match provider.resize_vm("test-id", "new-sz").await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.resize_vm, got {other:?}"),
        }

        match provider.pricing("reg", "sz").await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.pricing, got {other:?}"),
        }

        match provider.provision_ssh_key("key", "lbl").await {
            Err(AppError::Upstream(msg)) => {
                assert!(msg.contains("is not implemented in this build"));
            }
            other => panic!("expected Upstream for {name}.provision_ssh_key, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn bare_capabilities_and_recorder_contract() {
    let p = BareProvider;
    assert_eq!(p.display_name(), "Bare-metal (recorder)");
    assert_eq!(
        p.capabilities(),
        ProviderCapabilities {
            list: true,
            create: false,
            destroy: false,
            resize: false,
            pricing: false,
            ssh_keys: false,
        }
    );
    assert!(!p.is_implemented());
}

#[tokio::test]
async fn hetzner_capabilities() {
    let p = HetznerProvider::new();
    assert_eq!(p.capabilities(), ProviderCapabilities::all());
    assert!(p.is_implemented());
}

#[tokio::test]
async fn a_stored_credential_outlives_the_env() {
    let resolver = Arc::new(|provider: &str| {
        if provider == "hetzner" {
            Some(secrecy::SecretString::new("stored-vault-token-xyz".to_string().into_boxed_str()))
        } else {
            None
        }
    });

    let p = HetznerProvider::with_resolver(resolver)
        .with_base_url("http://127.0.0.1:9"); // unreachable base url to test auth header generation

    let server = MockServer::start().await;
    let p = p.with_base_url(server.uri());

    Mock::given(method("GET"))
        .and(path("/servers"))
        .and(header("Authorization", "Bearer stored-vault-token-xyz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "servers": []
        })))
        .mount(&server)
        .await;

    let vms = p.list_vms(None).await.expect("list should succeed using resolver token");
    assert_eq!(vms.len(), 0);
}

#[tokio::test]
async fn hetzner_label_selector_round_trips() {
    let server = MockServer::start().await;
    let p = HetznerProvider::with_token("test-tok").with_base_url(server.uri());

    Mock::given(method("GET"))
        .and(path("/servers"))
        .and(query_param("label_selector", "sovereign-server=srv-42"))
        .and(header("Authorization", "Bearer test-tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "servers": [{
                "id": 12345,
                "name": "srv-42-vm",
                "datacenter": { "location": { "name": "fsn1" } },
                "server_type": { "name": "cx22" },
                "public_net": { "ipv4": { "ip": "159.69.1.2" } },
                "status": "running"
            }]
        })))
        .mount(&server)
        .await;

    let vms = p
        .list_vms(Some("sovereign-server=srv-42"))
        .await
        .expect("filtered list should succeed");

    assert_eq!(vms.len(), 1);
    assert_eq!(vms[0].id, "12345");
    assert_eq!(vms[0].label, Some("srv-42-vm".to_string()));
    assert_eq!(vms[0].region, "fsn1");
    assert_eq!(vms[0].size, "cx22");
    assert_eq!(vms[0].public_ip, Some("159.69.1.2".to_string()));
    assert_eq!(vms[0].state, VmState::Running);
}

#[tokio::test]
async fn hetzner_create_sends_owned_labels_and_numeric_ssh_key_ids() {
    let server = MockServer::start().await;
    let provider = HetznerProvider::with_token("test-token").with_base_url(server.uri());
    let mut labels = BTreeMap::new();
    labels.insert("sovereign-server".to_string(), "srv-42".to_string());

    Mock::given(method("POST"))
        .and(path("/servers"))
        .and(header("Authorization", "Bearer test-token"))
        .and(body_json(serde_json::json!({
            "name": "web-01",
            "server_type": "cx22",
            "location": "fsn1",
            "image": "ubuntu-24.04",
            "ssh_keys": [1234],
            "labels": {"sovereign-server": "srv-42"}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "server": {
                "id": 98765,
                "name": "web-01",
                "datacenter": {"location": {"name": "fsn1"}},
                "server_type": {"name": "cx22"},
                "public_net": {"ipv4": {"ip": "159.69.1.10"}},
                "status": "running"
            }
        })))
        .mount(&server)
        .await;

    let vm = provider.create_vm(CreateVmRequest {
        region: "fsn1".into(),
        size: "cx22".into(),
        image: None,
        label: "web-01".into(),
        ssh_key_ids: vec!["1234".into()],
        labels,
    }).await.expect("managed VM create should succeed");

    assert_eq!(vm.id, "98765");
    assert_eq!(vm.public_ip.as_deref(), Some("159.69.1.10"));
}

#[tokio::test]
async fn hetzner_create_rejects_unowned_or_keyless_vm_requests() {
    let provider = HetznerProvider::with_token("test-token");
    let no_key = provider.create_vm(CreateVmRequest {
        region: "fsn1".into(),
        size: "cx22".into(),
        image: None,
        label: "web-01".into(),
        ssh_key_ids: vec![],
        labels: BTreeMap::from([("sovereign-server".into(), "srv-42".into())]),
    }).await;
    assert!(no_key.is_err());

    let no_owner = provider.create_vm(CreateVmRequest {
        region: "fsn1".into(),
        size: "cx22".into(),
        image: None,
        label: "web-01".into(),
        ssh_key_ids: vec!["1234".into()],
        labels: BTreeMap::new(),
    }).await;
    assert!(no_owner.is_err());
}

#[tokio::test]
async fn hetzner_reuses_exact_ssh_key_by_stable_name() {
    let server = MockServer::start().await;
    let provider = HetznerProvider::with_token("test-token").with_base_url(server.uri());
    let public_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBexamplekey sovereign-control-plane";
    Mock::given(method("GET"))
        .and(path("/ssh_keys"))
        .and(query_param("name", "sovereign-key-srv-42"))
        .and(header("Authorization", "Bearer test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ssh_keys": [{
                "id": 222,
                "name": "sovereign-key-srv-42",
                "public_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBexamplekey"
            }]
        })))
        .mount(&server)
        .await;

    let id = provider.provision_ssh_key(public_key, "sovereign-key-srv-42")
        .await.expect("exact existing key should be adopted");
    assert_eq!(id, "222");
}

#[tokio::test]
async fn hetzner_refuses_to_reuse_a_different_key_with_the_same_label() {
    let server = MockServer::start().await;
    let provider = HetznerProvider::with_token("test-token").with_base_url(server.uri());
    Mock::given(method("GET"))
        .and(path("/ssh_keys"))
        .and(query_param("name", "sovereign-key-srv-42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ssh_keys": [{
                "id": 222,
                "name": "sovereign-key-srv-42",
                "public_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOTHERKEY"
            }]
        })))
        .mount(&server)
        .await;

    let error = provider.provision_ssh_key(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBexamplekey", "sovereign-key-srv-42",
    ).await.expect_err("key label collision must fail closed");
    assert!(error.to_string().contains("different public key material"));
}

#[tokio::test]
async fn hetzner_destroy_waits_until_delete_action_succeeds() {
    let server = MockServer::start().await;
    let provider = HetznerProvider::with_token("test-token").with_base_url(server.uri());
    Mock::given(method("DELETE"))
        .and(path("/servers/123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "action": {"id": 42, "status": "running", "error": null}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/actions/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "action": {"id": 42, "status": "success", "error": null}
        })))
        .mount(&server)
        .await;

    provider.destroy_vm("123").await.expect("delete action success is required");
}

#[tokio::test]
async fn hetzner_destroy_surfaces_terminal_action_failure() {
    let server = MockServer::start().await;
    let provider = HetznerProvider::with_token("test-token").with_base_url(server.uri());
    Mock::given(method("DELETE"))
        .and(path("/servers/123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "action": {"id": 42, "status": "running", "error": null}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/actions/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "action": {"id": 42, "status": "error", "error": {
                "code": "action_failed", "message": "server locked"
            }}
        })))
        .mount(&server)
        .await;

    let error = provider.destroy_vm("123").await.expect_err("failed delete action must not report success");
    assert!(error.to_string().contains("server locked"));
}

#[tokio::test]
async fn hetzner_rejects_non_numeric_server_ids_before_request() {
    let provider = HetznerProvider::with_token("test-token");
    assert!(provider.destroy_vm("123/../../other").await.is_err());
    assert!(provider.resize_vm("123/../../other", "cx32").await.is_err());
}

