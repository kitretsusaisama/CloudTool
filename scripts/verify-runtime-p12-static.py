#!/usr/bin/env python3
"""Fail-closed source contract checks for P12 cloud credentials/providers/provisioning.

This is a static verifier. It does not replace cargo check/test or live Hetzner tests.
"""
from pathlib import Path
import tomllib

ROOT = Path(__file__).resolve().parents[1]

def read(path: str) -> str:
    target = ROOT / path
    if not target.is_file():
        raise SystemExit(f"FAIL missing required source: {path}")
    return target.read_text()

core = read("crates/sovereign-core/src/use_cases/cloud.rs")
storage = read("crates/sovereign-storage-sqlite/src/cloud.rs")
credential_migration = read("crates/sovereign-storage-sqlite/migrations/0040_cloud_credential.sql")
cloud_port = read("crates/sovereign-core/src/ports/cloud.rs")
cloud_trait = read("crates/sovereign-core/src/ports/storage.rs")
sqlite_storage = read("crates/sovereign-storage-sqlite/src/lib.rs")
hetzner = read("crates/sovereign-cloud/src/hetzner.rs")
bare = read("crates/sovereign-cloud/src/bare.rs")
commands = read("crates/sovereign/src/commands_server.rs")
jobs = read("crates/sovereign/src/daemon_jobs.rs")
job_cli = read("crates/sovereign/src/commands_job.rs")
contract_tests = read("crates/sovereign-cloud/tests/cloud_adapter_contract.rs")
provision_tests = read("crates/sovereign-storage-sqlite/tests/cloud_provision.rs")
server_use_cases = read("crates/sovereign-core/src/use_cases/server.rs")
manifest = tomllib.loads(read("Cargo.toml"))
sovereign_manifest = tomllib.loads(read("crates/sovereign/Cargo.toml"))
lock = tomllib.loads(read("Cargo.lock"))

checks: list[tuple[str, bool]] = []
def check(label: str, ok: bool) -> None:
    checks.append((label, bool(ok)))

check("cloud credential table has provider/account uniqueness", "UNIQUE (provider, account)" in credential_migration)
check("cloud credential ciphertext is binary and non-null", "ciphertext    BLOB NOT NULL" in credential_migration)
check("cloud credential metadata includes fingerprint and creator", "fingerprint   TEXT NOT NULL" in credential_migration and "created_by    TEXT NOT NULL" in credential_migration)
check("credential plaintext is encrypted through SecretsPort", "secrets.encrypt(trimmed.as_bytes())" in core)
check("decrypted provider token buffer is zeroizing", "Zeroizing::new(secrets.decrypt(&cred.ciphertext)?)" in core)
check("provider resolver returns SecretString", "Result<Option<SecretString>, AppError>" in core)
check("cloud credential set/rotate uses audited upsert", "upsert_cloud_credential_audited" in core and "kind::CLOUD_AUTH_SET" in core)
check("cloud credential clear uses audited delete", "delete_cloud_credential_audited" in core and "kind::CLOUD_AUTH_CLEAR" in core)
check("SQLite credential upsert and audit share one transaction", "let mut tx = pool.begin().await?" in storage and "append_audit(&mut tx, event).await?" in storage and "tx.commit().await?" in storage)
check("SQLite audited delete only emits audit when a row was deleted", "if deleted {" in storage and "append_audit(&mut tx, event).await?" in storage)
check("storage port exposes audited credential mutations", "upsert_cloud_credential_audited" in cloud_trait and "delete_cloud_credential_audited" in cloud_trait)
check("SQLite storage overrides audited mutations", "cloud::upsert_audited" in sqlite_storage and "cloud::delete_audited" in sqlite_storage)
check("ring direct dependency declared in workspace and sovereign", manifest.get("workspace", {}).get("dependencies", {}).get("ring") == "0.17.14" and sovereign_manifest.get("dependencies", {}).get("ring", {}).get("workspace") is True)
sovereign_lock = next((p for p in lock["package"] if p["name"] == "sovereign"), {})
check("ring recorded as direct sovereign lock dependency", "ring" in sovereign_lock.get("dependencies", []))
check("cloud create request carries provider SSH key IDs", "pub ssh_key_ids: Vec<String>" in cloud_port)
check("cloud create request carries ownership labels", "pub labels: std::collections::BTreeMap<String, String>" in cloud_port)
check("Hetzner create rejects missing SSH key and ownership identity", "requires at least one control-plane SSH key" in hetzner and "non-empty sovereign-server ownership label" in hetzner)
check("Hetzner request sends numeric SSH key IDs", '"ssh_keys": ssh_key_ids' in hetzner and "parse::<i64>()" in hetzner)
check("Hetzner request sends labels without serialization fallback", 'body["labels"] = serde_json::to_value(&req.labels)' in hetzner)
check("Hetzner list uses server-side label selector", '("label_selector", selector)' in hetzner)
check("Hetzner SSH key reconciliation checks exact public material", "map(normalize_public_key)" in hetzner and "existing_public_key.as_deref() != Some(requested_public_key.as_str())" in hetzner and "different public key material" in hetzner)
check("Hetzner SSH key reconciliation refuses duplicate name", "multiple Hetzner SSH keys are named" in hetzner)
check("Hetzner destroy waits for asynchronous action", 'wait_for_action(&client, &auth, action.action, "delete")' in hetzner)
check("Hetzner resize waits for asynchronous action", 'wait_for_action(&client, &auth, action.action, "resize")' in hetzner)
check("Hetzner action success/error/unknown states are distinct", '"success" => return Ok(())' in hetzner and '"error" =>' in hetzner and 'unknown status' in hetzner)
check("Hetzner action polling is bounded", "Duration::from_secs(180)" in hetzner and "Duration::from_secs(2)" in hetzner)
check("Bare is explicitly a recorder with non-create capabilities", '"Bare-metal (recorder)"' in bare and "create: false" in bare and "ssh_keys: false" in bare)
check("cloud regions do not invent regions for provider stubs", "refusing to return placeholder regions" in commands)
check("direct cloud create is disabled pending managed identity", "direct `cloud create` is disabled" in commands)
check("server add cloud syntax requires provider/region/size/label", "parts.len() != 3" in commands and "server-provision-{}" in commands)
check("server provisioning persists durable job", "job_kind::SERVER_PROVISION" in commands and "jobs.submit_job(new_job)" in commands)
check("server provision handler is wired", "ServerProvisionHandler::new" in read("crates/sovereign/src/daemon_jobs.rs"))
check("per-server SSH key uses encrypted PKCS8 and real Ed25519", "Ed25519KeyPair::generate_pkcs8" in jobs and "secrets.encrypt(pkcs8.as_ref())" in jobs)
check("stored SSH key is fingerprint/public/private pair validated", "stored control-plane SSH public/private keypair does not match" in jobs and "expected_fingerprint" in jobs)
check("provisioning adopts by stable server ownership label", 'format!("sovereign-server={server_id}")' in jobs and "provider.list_vms(Some(&label_filter))" in jobs)
check("ambiguous create never immediately issues a second create", "refusing to issue a second create" in jobs and "create outcome is ambiguous" in jobs)
check("provisioning requires Running and actual public IP", "VmState::Running" in jobs and "public IP has not been assigned" in jobs)
check("provisioning validates public IP syntax", "ip.parse::<std::net::IpAddr>()" in jobs)
check("provisioning registers actual provider ID and endpoint", "cloud_instance_id: Some(vm.id.clone())" in jobs and "hostname: ip.to_string()" in jobs)
check("enrollment token derivation is domain-separated HMAC", "Hmac::<Sha256>::new_from_slice" in jobs and "sovereign/server-provision/enrollment/v1\\0" in jobs)
check("enrollment token is persisted as a hash-only credential", "issue_recoverable_enroll_credential" in server_use_cases and "secret_hash: secret_hash.clone()" in server_use_cases)
check("job result persists only vault-encrypted enrollment token", jobs.count('"enroll_token_ciphertext"') >= 2 and '"enroll_token": enroll_token' not in jobs)
check("explicit job wait decrypts enrollment token", "secrets.decrypt(&ciphertext)" in job_cli and "connect_secrets().await" in job_cli)
check("job status redacts encrypted token bytes", "redact_durable_secret" in job_cli and "enroll_token_available" in job_cli)
check("no local/loopback IP fallback in provision handler", "127.0.0.1" not in jobs and "example-" not in jobs)
check("destroy waits for provider before local credential revocation", commands.index("provider.destroy_vm(vm_id).await") < commands.index("storage.revoke_credentials(s.id, None).await"))
check("destroy refuses unsettled dispatched commands", "has_dispatched_commands(s.id)" in commands and "keep credentials active" in commands)
check("server removal does not revoke credentials twice", "use_cases::server::remove_server(storage.as_ref(), s.id, \"cli\")" in commands)
check("provider SSH-key ID is checkpointed before VM create", "cloud_ssh_key_id" in jobs and "ctx.save_progress(&key_checkpoint)" in jobs)
check("SSH-key checkpoint is durable before the VM create call", jobs.index("ctx.save_progress(&key_checkpoint)") < jobs.index("provider.create_vm(request)"))
check("retrying provisioning reuses checkpointed SSH-key ID", "Retried run() calls reuse this checkpoint" in jobs and "progress.get(\"cloud_ssh_key_id\")" in jobs)
check("ambiguous SSH-key upload parks instead of auto-retrying", "cloud SSH-key upload outcome is uncertain" in jobs and "JobFailure::needs_operator" in jobs)
check("P12 adapter contract tests cover key payload, exact SSH key and delete action", all(name in contract_tests for name in (
    "hetzner_create_sends_owned_labels_and_numeric_ssh_key_ids",
    "hetzner_reuses_exact_ssh_key_by_stable_name",
    "hetzner_refuses_to_reuse_a_different_key_with_the_same_label",
    "hetzner_destroy_waits_until_delete_action_succeeds",
    "hetzner_destroy_surfaces_terminal_action_failure")))
check("P12 provisioning tests cover teardown ordering and key/idempotency contracts", all(name in provision_tests for name in (
    "server_remove_destroys_before_revoking",
    "create_is_adopted_not_repeated_after_a_timeout")))

failed = [label for label, ok in checks if not ok]
for label, ok in checks:
    print(("PASS " if ok else "FAIL ") + label)
# The recovery inspector is an observation path: it may read provider state,
# but it must never issue another provider SSH-key create request.
source = (ROOT / "crates/sovereign/src/daemon_jobs.rs").read_text()
handler_start = source.index("impl JobHandler for ServerProvisionHandler")
inspect_start = source.index("    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {", handler_start)
inspect_end = source.index("\n    }\n}\n\n/// `preview.up`", inspect_start)
inspect_body = source[inspect_start:inspect_end]
if "provider.provision_ssh_key(" in inspect_body:
    print("FAIL provisioning inspect must not mutate provider SSH-key state")
    failed.append("provisioning inspect must not mutate provider SSH-key state")
else:
    print("PASS provisioning inspect never reissues provider SSH-key upload")

if failed:
    raise SystemExit(f"{len(failed)} P12 static checks failed: {', '.join(failed)}")
print(f"PASS {len(checks) + 1} P12 static checks")
