# 12 — Cloud providers: a credential you can rotate, a VM you can find again

**Features:** F14 (cloud providers).
**Test family:** T12 (shared with doc 11) plus adapter contract tests.
**Gate:** G3.
**Depends on:** doc 11 (the enroll credential is what a freshly created VM is
given).

---

## 1. Baseline state (verified before P12 implementation)

One adapter is real. The other six are stubs that *look* like adapters, and the
CLI path that is supposed to use any of them never calls one.

| Thing | State | Evidence |
|---|---|---|
| Port | `CloudProvider` — 7 methods: `list_vms`, `create_vm`, `destroy_vm`, `resize_vm`, `pricing`, `provision_ssh_key`, identity | `ports/cloud.rs:99-133` |
| Registry | 8 shorthands; `bare` always, `hetzner` under its feature, six stubs under `--features full` | `registry.rs:36-55`; `sovereign-cloud/Cargo.toml:9-23` |
| Hetzner | **real** REST adapter; bearer token zeroized on drop | `hetzner.rs:87-96`, `:173-325` |
| AWS / Azure / GCP / DO / Oracle / Linode | stubs: `list/create/destroy/resize` return `Upstream("…stub")`; **`pricing` returns `$0.00` and `provision_ssh_key` returns a synthetic id** | `aws.rs:36-60` (same shape in the other five) |
| Hetzner token source | `HCLOUD_TOKEN` env only, read per call | `hetzner.rs:87-96` |
| `sovereign cloud auth` | prints "auth is implicit via env vars"; stores nothing | `commands_server.rs:279-286` |
| `sovereign cloud create` | builds the request with **`ssh_key_fingerprints: vec![]`** | `commands_server.rs:334-340` |
| `sovereign server add <provider>:…` | **never calls the provider.** Synthesizes `{label}.example-{shorthand}.com` as the hostname and stores the *size string* in `cloud_instance_id` | `commands_server.rs:154-172` |
| Create idempotency | none: no labels, no pre-create lookup, no post-timeout reconciliation | `hetzner.rs:195-223` |
| Bare | records what the operator says exists; returns `state: Running` with no IP | `bare.rs:40-56` |
| `destroy_vm` | treats `404` as success — the one correct idempotency in the crate | `hetzner.rs:225-241` |
| Credential persistence | none. Rotation means editing the unit's environment and restarting | — |
| "Recompile with `--features full` and link `sovereign-cloud-aws`" | **false** — no such crate exists in the workspace | `aws.rs:1-9`; `unknown_provider` at `ports/cloud.rs:138-142` promises an env-var path that does not exist |

### What is actually wrong

1. **Two adapters lie in the success direction.** A stub's `pricing` returns a
   valid-looking `$0.00` and `provision_ssh_key` a plausible id. A caller has
   no way to distinguish "free" from "not implemented". Every stub must fail
   the way a stub fails.
2. **Provisioning is theater.** `server add hetzner:fsn1/cx22/web1` creates a
   server row for a hostname that was never allocated and a VM that was never
   requested. The design (`ports/cloud.rs:79-86`) says a key is generated and
   passed at create time; the CLI passes an empty list, so even a real
   `cloud create` produces a VM the control plane cannot reach.
3. **An ambiguous create leaks a VM.** A POST that times out after Hetzner
   accepted it leaves a running box nobody recorded. The trait has no way to
   find it again because the request never sets a label the control plane could
   search by.
4. **The token lives in the environment of whatever started the daemon.**
   There is no rotation path, no audit of who set it, and `cloud auth` tells the
   operator to do the one thing the security model avoids.

---

## 2. Phase 12.1 — Credentials in the vault, not the environment

**Change.** A provider credential is a stored, encrypted, auditable row. The
environment stays supported as a bootstrap fallback, and it is *reported* as
such.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0040_cloud_credential.sql`

```sql
CREATE TABLE IF NOT EXISTS cloud_credential (
    id            BLOB PRIMARY KEY,
    provider      TEXT NOT NULL,                 -- shorthand
    account       TEXT NOT NULL,                 -- operator label; "" for default
    ciphertext    BLOB NOT NULL,                 -- SecretsPort::encrypt output
    fingerprint   TEXT NOT NULL,                 -- last 4 chars + sha256 prefix, for display
    created_at    INTEGER NOT NULL,
    rotated_at    INTEGER,
    created_by    TEXT NOT NULL,
    UNIQUE (provider, account)
);
```

- `modify:` `crates/sovereign-core/src/ports/storage.rs` — `upsert_cloud_credential`,
  `get_cloud_credential(provider, account)`, `list_cloud_credentials`,
  `delete_cloud_credential`.
- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — the SQL.
- `modify:` `crates/sovereign-core/src/use_cases/cloud.rs` (new) —
  `set_credential` (encrypt via `SecretsPort`, refuse when the vault is
  uninitialized), `show` (fingerprint only), `clear` (audited). The CLI side
  gets the cipher from `connect::connect_secrets()` (`connect.rs:147`), the
  same helper the secret commands use.
- `modify:` `crates/sovereign-cloud/src/registry.rs` — the registry receives a
  credential **resolver** `Fn(&str) -> Option<SecretString>`; `with_defaults()`
  keeps the env fallback and marks the source. `HetznerProvider::new()` stops
  reading the environment inside `auth_header`; the resolver injects it.
- `modify:` `crates/sovereign/src/commands_server.rs` — `cloud auth set|show|clear`:
  - `set --provider hetzner` reads the token from **stdin** (or
    `--token-file`), never argv:

```
sovereign cloud auth set --provider hetzner < token.txt
sovereign cloud auth show --provider hetzner
sovereign cloud auth clear --provider hetzner
```

- `modify:` `crates/sovereign/src/cli.rs` — `CloudCmd::Auth` becomes
  `AuthSet|AuthShow|AuthClear`.
- `modify:` `crates/sovereign/src/commands.rs` — `--dry-run` gate entries for
  `set`/`clear`.

**Exit criteria.** A stored token survives a daemon restart without the env
var; `auth show` prints only a fingerprint; `auth clear` makes the next call
report `unavailable: no credential for hetzner`; a token passed on argv is
rejected with a message that names stdin.

---

## 3. Phase 12.2 — Honest capabilities

**Change.** The binary can say what an adapter can actually do, and a stub
fails every method including the two that currently succeed.

**Files**

- `modify:` `crates/sovereign-core/src/ports/cloud.rs`

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub list: bool,
    pub create: bool,
    pub destroy: bool,
    pub resize: bool,
    pub pricing: bool,
    pub ssh_keys: bool,
}

fn capabilities(&self) -> ProviderCapabilities;   // no default impl

fn is_implemented(&self) -> bool {
    self.capabilities().create
}
```

- `modify:` the six stub adapters — `capabilities()` returns `default()` and
  **all seven methods** return
  `AppError::Upstream(format!("{} is not implemented in this build", …))`.
  `pricing` and `provision_ssh_key` stop returning fabricated success.
- `modify:` `crates/sovereign-cloud/src/bare.rs` — capabilities:
  `create: false, destroy: false, pricing: false, ssh_keys: false`; label it a
  *recorder*, not a provisioner.
- `modify:` `crates/sovereign-cloud/src/hetzner.rs` — all capabilities true.
- `modify:` `crates/sovereign/src/commands_server.rs` — new
  `sovereign cloud providers` prints `shorthand | display | implemented |
  credential source`. `cloud ls/create/destroy` on an unimplemented provider
  exits `AppExit::Unavailable` with one sentence, not an `Upstream` 500.
- `modify:` `ports/cloud.rs` — delete the two false strings: the
  `sovereign-cloud-aws` crate reference and the `SOVEREIGN_CLOUD_<NAME>_TOKEN`
  promise.

**Exit criteria.** `sovereign cloud pricing --provider aws --region us-east-1
--size t3.small` exits non-zero and says AWS is not implemented; `cloud
providers` shows six `no`; the trait has no method a stub can answer with a
fake success.

---

## 4. Phase 12.3 — Provisioning a real server

**Change.** `server add <provider>:region/size/label` becomes a job-backed
provisioning flow: key first, VM second, row third, enroll credential last.

**Files**

- `modify:` `crates/sovereign/src/commands_server.rs` — split the bare-metal
  and provider paths:

```
server add bare:<root@host>
    create the row (status Provisioning, cloud_provider = "bare")
    issue an enroll credential, print it        # doc 11.2

server add hetzner:fsn1/cx22/web1
    submit a `server.provision` job; `--wait` delegates to `job wait`
```

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `ServerProvisionHandler`:
  1. `provision_ssh_key(control_plane_pubkey, "sovereign-<server_id>")` — the
     control plane's key, generated on first use and stored encrypted;
  2. **pre-create lookup**: `list_vms(Some("sovereign-server=<server_id>"))`
     — if a VM already carries the label, adopt it instead of creating;
  3. `create_vm` with the provider-issued numeric `ssh_key_ids = [key_id]`
     **and** `labels: {"sovereign-server": "<server_id>"}`; the adapter
     validates both before sending the Hetzner request;
  4. poll `list_vms` until `Running` and `public_ip` is `Some`, bounded by the
     job deadline;
  5. register the server row with the **real** cloud id, region, size and
     public IP (not the synthesized `example-` hostname);
  6. issue/recover the same enrollment credential for this server identity;
     persist only vault-encrypted token bytes in the durable job result, and
     decrypt for the operator only at the explicit `job wait` boundary.
- `modify:` `crates/sovereign-core/src/ports/cloud.rs` — `CreateVmRequest.labels:
  BTreeMap<String, String>`; `VmInfo` already carries the id and IPs.
- `modify:` `crates/sovereign-cloud/src/hetzner.rs` — send labels; implement
  `list_vms` filtering by label (Hetzner supports a `label_selector` query
  parameter) so the pre-create lookup is a server-side filter, not a scan.
- `modify:` `crates/sovereign/src/commands_server.rs` — `server remove --destroy`
  destroys the VM (idempotent on 404) **before** revoking the credential;
  refuses when the provider reports no destroy capability.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `ServerProvisionHandler`
  settles `ambiguous` when the create call times out. Its `inspect` re-runs the
  label lookup: found → adopt; absent → safe to reissue.

**Ambiguity rule.** A create that may have landed is never repeated without
the label lookup. This is the same I4 contract the engine enforces for deploys,
applied to the one cloud call that costs money.

**Exit criteria.** `server add hetzner:fsn1/cx22/web1 --wait` creates exactly
one VM, installs one key, registers one row with the real id/IP, and prints one
enroll token. Killing the daemon between the POST and the poll, then
restarting, adopts the existing VM rather than creating a second. Two
concurrent submissions for the same server id produce one VM (the second
inspection finds the first).

---

## 5. What stays out of this slice

- **A second real provider.** The trait, registry and credentials are ready;
  the next adapter is a mechanical addition. Shipping a second one now would
  double the contract-test surface before the first one's provisioning path is
  proven on a real account.
- **Multi-account per provider.** The schema has an `account` column so a
  later slice can add it without a migration; the CLI uses the default account.
- **Pricing beyond Hetzner's static table.** `pricing` remains per-adapter and
  cached by the CLI; a live pricing API is not required for provisioning.

---

## 6. Test family

| Test | Asserts |
|---|---|
| `a_stub_fails_every_method` (×6) | all seven methods return `Upstream`; `capabilities()` is empty |
| `a_stored_credential_outlives_the_env` | create with env unset, restart, list succeeds via vault |
| `a_token_never_enters_argv` | `auth set` with `--token` is rejected with guidance |
| `create_is_adopted_not_repeated_after_a_timeout` | simulated POST timeout → label lookup → one VM |
| `provisioning_registers_the_real_ip` | row's hostname/IP/cloud id equal the adapter's answer |
| `provisioning_uses_the_provisioned_key` | create body's `ssh_keys` contains the control-plane key |
| `server_remove_destroys_before_revoking` | order asserted; a failed destroy keeps the credential valid |
| `hetzner_label_selector_round_trips` | wiremock: `label_selector` sent, parsed response filtered |
| `hetzner_reuses_exact_ssh_key_by_stable_name` | retries adopt only an identical named public key |
| `hetzner_refuses_to_reuse_a_different_key_with_the_same_label` | key-name collision cannot change VM access |
| `hetzner_destroy_waits_until_delete_action_succeeds` / `...terminal_action_failure` | deletion is not reported successful before provider action settlement |
| `recoverable_enrollment_credential_is_stable_across_retries` | provisioning retry does not rotate a valid token |

---

## 7. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 12.1 | credential table + vault + `cloud auth` | every later call needs a token it can read |
| 12.2 | capabilities + honest stubs | the CLI must not fake success while 12.3 is built |
| 12.3 | provisioning job + labels + adopt | the feature the other two exist to support |

---

## 7. Implementation status — 2026-11-23 baseline update

The implementation in this repository now covers the P12.1–P12.3 code paths. This is an implementation update, **not** a production-acceptance declaration.

| Area | Implemented behavior | Remaining qualification |
|---|---|---|
| 12.1 credentials | Provider token encrypted through `SecretsPort`; metadata-only fingerprint display; audited set/rotation/clear; SQLite upsert/delete plus audit are committed in one transaction; resolver fails closed on vault decryption errors; env token is a bootstrap fallback. | Verify vault restart/rotation on a real installation and inspect permissions/backup handling for the master key. |
| 12.2 capabilities | Provider adapters report explicit capabilities; Bare is a recorder; unimplemented cloud adapters fail instead of returning synthetic pricing or key IDs; CLI checks operation-specific capability flags. | Compile/test every feature combination, including `--no-default-features` and `--features full`. |
| 12.3 provisioning | Durable `server.provision` job; per-server Ed25519 keypair encrypted at rest; exact SSH-key name/material reconciliation; provider numeric key IDs; ownership label; create-time SSH key; label-based pre-create and timeout recovery; readiness polling; actual provider ID/IP persisted; deterministic enrollment token derivation; only vault-encrypted token bytes in job results; explicit `job wait` decrypts the token for the operator. | Real Hetzner project qualification; daemon kill/restart at every external-effect boundary; rate-limit and delayed-label visibility testing; actual agent bootstrap/enrollment remains separate. |
| Teardown | Provider delete action is polled to terminal success; local credentials are retained on error, unknown action, inspection failure, or timeout; dispatched agent commands must settle first. | Real provider action-failure and 404 behavior qualification. |

### P12 safety decisions

- A provider create that may have succeeded but is not yet visible by the ownership label remains **ambiguous**. The job does not issue another paid create while visibility is uncertain. An operator must restore observability or resolve the provider state.
- Direct `cloud create` is disabled because its current CLI contract cannot attach a control-plane-owned SSH key or persist a recoverable server identity. Use `server add <provider>:<region>/<size>/<label>` for managed provisioning.
- A provisioning enrollment token is deterministically derived from the encrypted per-server Ed25519 private key using domain-separated HMAC-SHA256. The credential store persists only the token hash; the durable job result stores only vault-encrypted token bytes. `job status` redacts the ciphertext, while explicit `job wait` decrypts it for delivery. A retry returns the same token while it remains active; it refuses to silently mint a replacement after consumption, revocation, or expiry.
- Hetzner create requires a positive numeric SSH-key ID and the `sovereign-server` ownership label. Destroy and resize wait for the provider action to reach a terminal state.

### Verification status

The environment used for this implementation did not contain `cargo`, `rustc`, or `rustfmt`; therefore Rust formatting, compilation, unit tests, integration tests, and Clippy have **not** been executed here. Static contract checks and SQLite schema/audit exercises are supplied in `scripts/verify-runtime-p12-static.py` and `scripts/verify-runtime-p12-sqlite.py`. No real Hetzner credentials were available, so live create/delete tests were not run. Do not mark G3 or P12 production accepted until the host-side Rust suite and live-provider failure-injection matrix pass.

