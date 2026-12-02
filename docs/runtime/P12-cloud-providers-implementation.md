# P12 — Cloud providers implementation and qualification record

**Baseline:** P11.28l / Sovereign Slice 26  
**Implementation date:** 2026-11-23  
**Scope:** F14, P12.1–P12.3  
**Status:** Implemented in source; not Rust-qualified or production-accepted.

## 1. Delivered scope

| Area | Delivered behavior | Important boundary |
|---|---|---|
| Provider credentials | Encrypted through `SecretsPort`; provider/account unique key; metadata-only fingerprint display; audited set, rotation and clear; SQLite mutations share a transaction with the audit event. | The master-key lifecycle, backup/restore and vault recovery must be qualified on the target installation. |
| Credential resolution | Hetzner reads a stored vault credential through a `SecretString` resolver; environment token remains a bootstrap fallback; vault decryption failure aborts provider operations. | No credentials are included in command-line arguments. |
| Capabilities | Each adapter advertises individual capabilities. Bare is a registration/recorder adapter. AWS, Azure, GCP, DigitalOcean, Oracle and Linode remain explicit non-capable stubs. | No claim of multi-cloud provisioning. |
| Hetzner key lifecycle | Stable named SSH key upload; exact public-key material check; duplicate names and mismatches fail closed; a timeout is reconciled before treating the upload as absent. | Remote SSH-key deletion/garbage collection is not implemented in this phase. |
| VM provisioning | Durable `server.provision` job; actual Ed25519 keypair generated per server; encrypted private PKCS#8; numeric Hetzner key ID; ownership label; readiness polling; real cloud ID and IP registered. | A live Hetzner project and a real server enrollment test are still required. |
| Create recovery | Pre-create label lookup; exact-one adoption; multiple matches park for operator action; a create with uncertain outcome is never repeated while provider visibility is absent or uncertain. Provider SSH-key IDs are checkpointed before VM creation; ambiguous key-upload outcomes park for operator reconciliation. | This intentionally prefers a parked paid resource over duplicate paid VM creation or repeated key-upload effects. |
| Enrollment delivery | Stable domain-separated HMAC token per server identity; active token is recovered on retry; consumed, revoked or expired credentials do not silently rotate. Durable job stores only vault-encrypted token bytes. | The operator receives the plaintext only at explicit `job wait`; protect terminal output and shell/session transcripts. |
| Teardown | `server remove --destroy` validates capability and instance ID, requires dispatched commands to settle, waits for the Hetzner delete action, then revokes local credentials and removes the row. | Provider 404 is idempotent success. Any uncertain action leaves local credentials active for reconciliation. |

## 2. Provisioning invariants

1. **Identity first:** the server UUID is allocated before the external call and is the ownership label key (`sovereign-server=<server_id>`).
2. **Key before VM:** the control plane creates or retrieves one stable Ed25519 keypair, verifies the public-key fingerprint and private/public correspondence, and uploads only the public key to Hetzner.
3. **Create is not retryable by absence:** after a possibly successful create POST, absence from a label query does not prove non-creation. The job remains ambiguous and must not issue another POST.
4. **No fabricated endpoint:** only a syntactically valid provider public IP is registered; no localhost/example hostname fallback exists.
5. **Recoverable token identity:** HMAC-SHA256 uses a domain-separated context and the encrypted per-server private key as key material. The credential table stores the token hash; the job result stores vault ciphertext only.
6. **Delete before revoke:** local credentials stay active until the provider confirms terminal delete success or the provider says the VM is already absent.

## 3. Failure-injection matrix

| Failure point | Expected behavior | Retry/recovery rule |
|---|---|---|
| Vault not initialized | Provisioning fails before cloud effects. | Initialize vault, then resume the same durable job. |
| Stored provider credential cannot decrypt | Provider operation fails closed. | Repair/restore vault; do not silently fall back to an empty credential. |
| SSH key already exists with same name and same key | Adopt exact key ID. | Continue without duplicate upload. |
| SSH key name exists with different key or duplicate named keys | Fail closed. | Operator must resolve provider-side key identity. |
| SSH-key create returns timeout/HTTP failure | Adapter queries by stable name and adopts only exact key material. | If no exact key is visible or reconciliation fails, park for operator action; do not automatically issue another upload. |
| VM create POST times out after provider accepted | Query by server ownership label. | Exact one found: adopt. Multiple: needs operator. None/lookup failure: ambiguous, no second create. |
| VM exists but is pending or has no IP | Keep polling within bounded readiness window. | Retry adopts the same ownership-labelled VM. |
| Provider returns malformed public IP or incomplete identity | Park for operator action; do not register a synthetic endpoint. | Repair metadata or reconcile manually. |
| Server registration fails after VM creation | Return retryable failure. | Later attempt finds and adopts same labelled VM and validates existing row identity. |
| Enrollment-token encryption fails after issuing credential | Park for operator action; no plaintext job result. | Retry recovers the deterministic active token and retries encryption. |
| Enrollment credential already consumed, revoked or expired | Refuse to mint a different token for the same identity. | Create a new server identity or perform an explicit future token-rotation workflow. |
| Delete request network/HTTP error | Keep local row and credentials. | Inspect provider state, then retry; a 404 is idempotent success. |
| Delete action reports `error`, unknown state, cannot be inspected, or times out | Keep local credentials active and do not remove the row. | Operator reconciles provider state and retries. |
| Unsettled dispatched agent command exists | Refuse removal before provider deletion. | Wait for acknowledgement or explicitly resolve command state. |
| Audit insert fails during credential write/clear | SQLite transaction rolls back credential mutation. | Retry after repairing audit storage. |

## 4. Operator workflow

The default account is the empty account label. Store the provider token through stdin or a protected file; never pass it as an argv value.

```sh
sovereign cloud auth set --provider hetzner < /secure/path/hcloud-token
sovereign cloud auth show --provider hetzner
sovereign cloud providers
sovereign server add hetzner:fsn1/cx22/web1 --wait
```

The successful `job wait` response contains the one-time enrollment URL and token. Treat the token as a secret and transfer it directly to the agent enrollment flow. If the wait client disconnects, run `sovereign job wait <job-id>` again while the credential remains active; the recovered token is the same. `sovereign job status` does not print token ciphertext or plaintext.

For removal, drain the server and wait until dispatched commands settle, then:

```sh
sovereign server remove <public-ip> --destroy
```

Do not clear the Hetzner API credential before managed cloud teardown. A failed/ambiguous delete intentionally leaves the local credentials active so a later attempt can reconcile the provider-side resource.

## 5. Verification record

The provider SSH-key ID is durably checkpointed before the VM-create step. The `inspect` path consumes the checkpoint and does not call the provider SSH-key provision method; uncertain key-upload responses park for operator reconciliation rather than automatically reissuing the upload.

The following checks ran in the supplied implementation environment:

- `python3 scripts/verify-runtime-p12-static.py` — 55/55 source-contract checks passed.
- `python3 scripts/verify-runtime-p12-sqlite.py` — 5/5 SQLite migration/transaction exercises passed.
- `python3 scripts/verify-runtime-p11-28l.py` — 71/71 regression checks passed.
- `python3 scripts/verify-runtime-p11-28l-nginx-runtime.py` — isolated actual-Nginx syntax/runtime smoke checks passed; no live production Nginx config was mutated.

Rust validation was **not run** because `cargo`, `rustc` and `rustfmt` were not installed in the environment. Therefore no claim is made that Rust code compiles, tests pass, or Clippy is clean. No Hetzner credentials were available; no live provider create/delete was attempted.

## 6. Exit gate before production acceptance

- [ ] Run `cargo fmt --all -- --check`.
- [ ] Run `cargo check --workspace --all-targets` and the production feature combinations (`--no-default-features`, default, `--features full`).
- [ ] Run `cargo test --workspace --all-targets` and `cargo clippy --workspace --all-targets -- -D warnings`.
- [ ] On a dedicated Hetzner test project, verify key upload, server creation, label selector, readiness, real IP registration, agent enrollment, delete action and 404 idempotency.
- [ ] Kill/restart daemon at every external-effect boundary: SSH-key upload, VM create, post-create adoption, row registration and token-result persistence.
- [ ] Inject delayed label visibility, provider rate limits, action polling errors, malformed responses and transient SQLite failures.
- [ ] Verify vault backup/restore and rotation, OS-level file permissions and secret redaction in service logs, audit records, job status and support bundles.
- [ ] Define cleanup/retention for per-server control-plane SSH keys and provider-side Hetzner SSH-key records.
- [ ] Confirm agent bootstrap uses the returned enrollment token exactly once and transitions the server from `Provisioning` to `Healthy`.

**Verdict:** P12 source implementation is materially hardened, but P12 is not production accepted until the Rust toolchain checks and live-provider failure-injection gate pass.
