# Sovereign Rego Policy Engine (P23)

P23 adds in-process Rego policy evaluation through `regorus` 0.15.0. Policy is evaluated in the CLI for early feedback and again inside the local or remote deploy worker immediately before deploy side effects. The worker-side result is authoritative. If loading policy state, compiling a rule, evaluating a rule, or persisting the decision/audit record fails, the deploy fails closed.

## Commands

```sh
# Evaluate and append a durable decision/audit record
sovereign policy check --app api --env prod

# Inspect installed built-in and custom packs
sovereign policy list

# Install a custom Rego 1 pack
sovereign policy install ./team-baseline.rego --id team_baseline

# Enable or disable a pack (the `baseline` pack cannot be disabled)
sovereign policy enable cost
sovereign policy disable migrations/large_table_alter_warn

# Show the four migration safety templates
sovereign policy templates

# Explicitly accept a WARN at deploy time; DENY cannot be overridden
sovereign deploy --app api --policy-warn-allow
```

Canonical migration pack IDs use dots, for example `migrations.lock_timeout_required`. The CLI also accepts the slash form shown in the V2 roadmap as an alias. `policy check` writes a durable evaluation record, so it is not a read-only operation and appears in dry-run plans as an audited action.

## Decisions

- **ALLOW**: no enabled pack returned a denial or warning.
- **DENY**: one or more enabled packs returned a denial. There is no CLI override.
- **WARN**: one or more packs returned warnings and no denial. Deploy remains blocked unless `--policy-warn-allow` was explicitly supplied. The override flag is carried in the durable job payload and recorded with the decision in the SQLite evaluation table and append-only audit event.

No enabled pack is a policy configuration error, not an implicit allow. A Rego compile/evaluation timeout, malformed result, missing source, or audit persistence failure is fail-closed.

## Execution and trust boundaries

The evaluator ships without Regorus HTTP, network, URL-query, YAML, or other optional host-facing built-in feature groups. Rego sees only a bounded JSON object assembled by Sovereign. Custom packs are limited to 256 KiB each, 128 packs and 4 MiB total source; the JSON input is limited to 1 MiB; policy evaluation is limited to 150 ms. Policy source length is bounded by the evaluator. Custom packages must be exactly `data.sovereign.custom.<id>` and must define both `deny` and `warn` partial sets.

OCI image verification uses Cosign with a static operator-owned public key. Deployable image references must be immutable digest references in the form `registry.example/team/app@sha256:<64 hex characters>`; mutable tags are denied to avoid a verify-tag-then-pull-tag race. The default key path is `/etc/sovereign/trust/cosign.pub`; `SOVEREIGN_COSIGN_PUBLIC_KEY` can point to a different operator-managed key. The key and Cosign executable must be root-owned, non-symlink regular files; their ancestor directories must also be root-owned and not group/world-writable. Cosign is invoked without a shell, with a cleared environment and only explicit registry-auth environment variables forwarded.

The policy audit ledger stores the input hash, policy hash, decision, reasons, evaluated pack IDs, actor, and WARN override flag. Raw policy input is not stored because it may contain application configuration. The custom Rego source is stored in `policy_pack` with a SHA-256 digest and version. Built-in sources are compiled into the release binary; the database stores their enablement state.

## Evidence and enforcement status (important)

The deploy-input adapter consumes signed, short-lived Ed25519 evidence for encryption and cost facts. It does not trust declarations in `app.yaml` as proof of provider state. The evidence verification path and offline signing helper are implemented; however, the signing helper is not a cloud/KMS/billing collector. An external infrastructure attestor must query the authoritative provider APIs, protect its private key outside the Sovereign fleet, and publish the signed envelope. Until that attestor and out-of-band trust-key installation are operational, missing or stale evidence remains false/unknown and production deployments fail closed.

For database-backed apps, the adapter reads canonical `database.type`, `database.resource_id` and `database.pool.lock_timeout`. It inspects the current Git branch's migration SQL and the next two SemVer release branches, including matching `migrations/expand/` and `migrations/backfill/` artifacts. The scanner is bounded and fails closed on missing release branches, inaccessible credentials, unsupported SQL, symlinks, oversized trees and ambiguous table mappings. This is source-implemented but still needs runtime qualification against representative Git providers and repository layouts.

For PostgreSQL, the adapter decrypts the configured database URL from the active secret store and reads `pg_stat_user_tables`. Only recently analyzed catalog rows are passed as known evidence. Unqualified table names are accepted only when unique across schemas; ambiguous names remain unknown. The PostgreSQL probe has a service-backed CI test. The current database engine support is PostgreSQL; there is no MySQL catalog probe. Missing privileges, stale stats, unrecognized names or query failures leave the count unknown, and the relevant rules deny rather than assume a small table. PostgreSQL live CI and production grants still need qualification.

The signed cost envelope contains the observed egress, corresponding budget and approved instance-type set, plus a billing period start/end and observation timestamp. Egress is cumulative from the period start through the observation time. The signer and daemon reject stale observations, inactive periods, future timestamps and periods longer than 366 days. This is evidence transport, not a provider metrics integration. The provider-side collector must establish that observed usage and budget use the same billing window and sign only current data; a manually authored payload must not be treated as authoritative just because it has a valid signature.

The public-read bucket rule is callable through `sovereign policy check-bucket` and the durable `authorize_bucket_change` use case. The current repository still has no object-storage provider or bucket mutation API. Any future bucket or resource mutator must call this authorization immediately before the side effect; the CLI check alone does not enforce a provider mutation.

OCI images are checked through Cosign using immutable digest references and a static operator-owned public key. Native `.sov` artifacts use `cosign verify-blob`; the artifact is opened without following symlinks, the signature sidecar is copied to a private temporary snapshot, and the exact streamed bytes are hashed and verified. The source path is implemented; CI still needs to exercise the compiled Sovereign verifier under the actual service identity and a pinned Cosign release.

## Release / qualification notes

The workspace pins `regorus = 0.15.0` with default features disabled and only `std` and `regex` enabled. This avoids pulling the `full-opa` HTTP/network/URL feature set into the evaluator. The repository `Cargo.lock` still does not contain Regorus and must be regenerated on a Rust-toolchain-enabled host. This runtime did not have Cargo/rustc/rustfmt available, so `cargo --locked`, Rust tests, Clippy, dependency audit and lockfile resolution were not executed. Do not treat this source increment as a production-qualified policy rollout until those gates and the external evidence-provider integrations above pass.

## Signed platform evidence (P23.02 / P23.05)

The deploy adapter no longer treats `app.yaml` booleans as proof of encryption, egress usage or instance class. It loads root-managed, short-lived Ed25519 envelopes from `/var/lib/sovereign/policy-evidence/` and verifies them with the out-of-band raw/base64 Ed25519 public key at `/etc/sovereign/trust/policy-evidence-ed25519.pub`. Evidence is bound to the exact application ID and environment. Database encryption evidence is additionally bound to `database.resource_id`. Encryption evidence is valid for at most 24 hours; egress/cost evidence is valid for at most 15 minutes. A missing, expired, malformed, mis-bound or incorrectly signed envelope is not evidence and remains fail-closed.

A trusted infrastructure controller may create the signed envelope with `scripts/sign-policy-evidence.py`. The private key belongs only on that controller; never install it on a Sovereign daemon or commit it to source control. Example payload schemas:

```json
{
  "schema_version": 1,
  "kind": "sovereign.policy.evidence.v1",
  "app_id": "<sovereign-app-uuid>",
  "environment": "prod",
  "resource_id": "provider-database-resource-id",
  "encryption_at_rest": true,
  "algorithm": "AES-256-GCM",
  "key_reference_sha256": "<64-hex-sha256-of-kms-key-reference>",
  "source": "provider-kms-attestor",
  "issued_at_unix": 1795950000,
  "expires_at_unix": 1795953600
}
```

```json
{
  "schema_version": 1,
  "kind": "sovereign.policy.evidence.v1",
  "app_id": "<sovereign-app-uuid>",
  "environment": "prod",
  "period_start_unix": 1795910400,
  "period_end_unix": 1798502400,
  "observed_at_unix": 1795950000,
  "observed_egress_bytes": 1048576,
  "egress_budget_bytes": 1073741824,
  "instance_type": "c3-standard-4",
  "allowed_instance_types": ["c3-standard-4", "c3-standard-8"],
  "source": "provider-cost-attestor",
  "issued_at_unix": 1795950000,
  "expires_at_unix": 1795950600
}
```

The timestamps in the following schema are illustrative only; replace them with a fresh `issued_at_unix` and `expires_at_unix` immediately before signing. For example, use `now=$(date +%s)` and set expiry to `now + 3600` for encryption evidence or `now + 600` for cost evidence.

Create an envelope and an out-of-band public trust key:

```sh
scripts/sign-policy-evidence.py \
  --kind encryption --payload encryption.json \
  --private-key /secure/controller/policy-evidence-ed25519.pem \
  --output encryption.json.signed \
  --export-trust-key policy-evidence-ed25519.pub
```

Install the trust key and per-app envelopes using a privileged configuration-management channel, not a deployment job. The helper refuses to overwrite an existing envelope, and private key permissions must be 0600 or stricter. The signing helper signs facts; it does not query a cloud/KMS/billing provider. The attestor must obtain these facts from authoritative provider APIs and protect its signing key. A hand-authored payload is not provider attestation merely because it is signed.

## Migration inventory and database evidence (P23.03 / P23.04)

For a database-backed app, the worker inspects the configured Git source and release refs. Release branches must follow `release/<major>.<minor>.<patch>` or `release/v<major>.<minor>.<patch>`. It inspects the next two greater releases (or the two highest releases for a mainline deployment), reads bounded SQL files from the current branch, and looks for matching `migrations/expand/` and `migrations/backfill/` SQL files in both following releases. Missing branches, inaccessible credentials, SQL it cannot safely tokenize, symlinks, excessive file counts/sizes, or unreadable evidence makes the inventory incomplete and the database deploy is denied by the expand/contract pack.

The scanner currently classifies destructive `DROP TABLE`, `DROP COLUMN`, `RENAME COLUMN` and `ALTER COLUMN ... TYPE` operations, table alterations, index creation, PostgreSQL `CONCURRENTLY`, and MySQL `ALGORITHM=INPLACE, LOCK=NONE`. A SQL file touching multiple tables is deliberately classified with an ambiguous table marker; one row count must not be applied to several independent tables.

For PostgreSQL, the adapter decrypts the configured database URL reference from the active secret store and queries `pg_stat_user_tables` with one short-lived connection. Only entries analyzed in the previous 24 hours are passed as known row-count evidence. Missing privileges, stale stats, unrecognized table names or query failures leave the count unknown; the large-table/index rules deny rather than assume a small table. The SQL URL and secret bytes are never added to Rego input, policy audit records or tracing fields.

## Bucket/resource configuration changes (P23.06)

`sovereign policy check-bucket --app api --env prod --bucket customer-data --acl public-read` evaluates and durably audits a `config_change` policy decision. `public-read` is denied by the mandatory baseline; `private` is allowed subject to any enabled custom packs. Provider adapters must call `commands_policy::authorize_bucket_change` immediately before every bucket ACL/provisioning mutation and must not cache or reuse a previous Allow decision. This repository still has no object-storage provider or bucket mutation API, so the reusable authorization boundary and CLI are delivered but actual provider-side integration remains open.

## Native artifact signatures (P23.07)

Native `.sov` artifacts are verified with `cosign verify-blob` using the same operator-owned static Cosign public key. The signature sidecar is `<artifact>.sig`. Artifact bytes are opened without following symlinks and streamed once to Cosign stdin while Sovereign computes the SHA-256 reference, avoiding a hash/verification path race. Missing signatures, untrusted key/binary paths, oversized artifacts, timeout, output overflow or verification failure produce a deny. The verifier is a source-level integration; it still needs an end-to-end test against the pinned Cosign binary and a real artifact on the target host.

## Runtime qualification (P23.08)

CI includes the offline signer test and P23 static verifier. The additional Cosign integration job exercises a disposable local OCI registry and `verify-blob` with ephemeral keys. It is not a substitute for exercising the compiled Sovereign binary under the actual `sovereign` service identity. PostgreSQL metadata tests, signed-provider tests, deployment-side DENY/WARN/audit persistence, and fail-closed fault injection must pass in toolchain-enabled CI before enabling production policy enforcement.
