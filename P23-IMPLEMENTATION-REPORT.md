# P23 — OPA / Rego Policy Engine: P23.01–P23.08 implementation report

**Source implementation:** expanded across all eight workstreams.  
**Build status:** blocked because `Cargo.lock` does not contain the pinned `regorus` package and no Rust toolchain/network is available in this execution environment.  
**Production status:** not qualified; do not enable production cutover based on static checks.

## Executive status

| Workstream | Source status | Runtime / external qualification |
|---|---|---|
| P23.01 Build and dependency closure | Regorus 0.15.0 pinned in workspace; evaluator feature set isolated; dependency checks wired | **Open:** lockfile regeneration, compile, tests, rustfmt, Clippy, cargo-deny |
| P23.02 Encryption evidence | Ed25519 envelope verification, app/environment/database-resource binding, TTL and trust-path checks, offline signer utility | **Open:** provider/KMS attestor and out-of-band key provisioning |
| P23.03 Migration inventory | Bounded Git release-branch inspection, current-branch SQL analysis, next-two-release expand/backfill matching, fail-closed parsing and filesystem checks | **Open:** runtime qualification against representative Git providers/repositories |
| P23.04 Database/index inspection | PostgreSQL `pg_stat_user_tables` query with recent-analyze gate; index/concurrency parsing; ambiguous unqualified table names rejected | **Open:** live PostgreSQL service job; no MySQL catalog adapter; operational stats/grants qualification |
| P23.05 Cost evidence | Signed egress-budget and instance-type evidence contract, signature/TTL/context validation, Rego DENY/WARN rules | **Open:** authoritative provider/billing metrics collector and billing-window semantics |
| P23.06 Bucket/configuration authorization | Reusable `authorize_bucket_change` policy gate, durable audit, `sovereign policy check-bucket`, public-read Rego rule | **Open:** repository has no object-storage provider mutation API; future mutators must call the gate immediately before mutation |
| P23.07 Native artifact trust | OCI digest-pinned Cosign verification and native `.sov` `verify-blob` verification; signature snapshot and artifact streaming | **Open:** run compiled Sovereign verifier under the service identity with pinned Cosign and production trust configuration |
| P23.08 Qualification | Static verifier, signed-evidence integration test, PostgreSQL and Cosign CI jobs, policy test scenarios | **Open:** all Rust/Cosign/Postgres CI jobs must execute and pass; production fault-injection and DENY/WARN/audit tests pending |

## P23.01 — Build and dependency closure

- Workspace dependency pins `regorus = 0.15.0`, disables default features and enables only `std` and `regex`.
- `sovereign-policy-rego` consumes the workspace dependency.
- Policy input and custom pack sizes are bounded; evaluator timeout is 150 ms; HTTP/network/URL-query feature groups are not requested.
- **Blocker:** `Cargo.lock` has no `name = "regorus"` entry. The CI workflow uses `--locked`, so lockfile regeneration is mandatory. No Cargo, rustc, rustfmt or network access was available here. Do not hand-edit the lockfile or claim a successful compile.

## P23.02 — Encryption evidence

- Root-managed public trust key: `/etc/sovereign/trust/policy-evidence-ed25519.pub` (raw 32 bytes or base64 raw Ed25519 key).
- Signed envelopes are read from `/var/lib/sovereign/policy-evidence/encryption/<app-id>.json`.
- Evidence is bound to app ID, environment and exact `database.resource_id`; schema is strict; TTL is at most 24 hours.
- The offline signing helper signs canonical payloads but does not query KMS/cloud provider state. The private key must remain on a separate trusted infrastructure attestor. Manual signed input is not an authoritative attestation.

## P23.03 — Migration inventory

- Uses the stored Git source and active deploy-key secret; SSH inventory fails closed without an explicit active deploy key and does not accept an ambient SSH agent.
- Supports `release/<major>.<minor>.<patch>` and `release/v<major>.<minor>.<patch>` branches; inspects the next two greater releases or the two highest releases for mainline deploys.
- Scans bounded SQL in the current branch; checks matching expand and backfill files in both future branches.
- Refuses symlinks, excessive entry/file/byte/depth counts, unreadable paths, malformed SQL and unsupported procedural SQL.
- SQL classifications include drop/truncate/delete/rename/type-changing operations, table alteration, index creation, PostgreSQL `CONCURRENTLY`, and MySQL `ALGORITHM=INPLACE, LOCK=NONE`. Multi-table migrations are marked ambiguous rather than assigned one table's row count.

## P23.04 — PostgreSQL metadata and index inspection

- Reads `pg_stat_user_tables` using the configured database URL decrypted from the active secret store, with bounded connection/query timeouts and no URL in policy inputs/logs.
- Stats must have been analyzed in the last 24 hours. Qualified table names map directly; unqualified names are accepted only if unique across schemas. Unknown/ambiguous counts fail closed in Rego.
- Rego enforces large-table ALTER and concurrent index rules. The source supports PostgreSQL table stats only; `KNOWN_DB_TYPES` remains PostgreSQL-only and no MySQL metadata adapter is included.
- A service-backed PostgreSQL test creates a test table, analyzes it, checks catalog evidence and removes it. This CI job has not run in this environment.

## P23.05 — Cost evidence

- Signed cost envelopes bind app/environment, contain observed egress bytes, corresponding budget bytes, instance type and approved instance-type list, and expire after at most 15 minutes. They also include billing-period start/end and observation time; the validator requires a current observation inside the active period (maximum 366 days). Egress is cumulative from period start through observation time.
- Rego denies production deployment without verified cost evidence, over-budget observations and unapproved instance classes; it warns at 80% budget usage.
- The signer is an envelope writer, not a cloud/billing collector. An external provider controller must collect values from a trusted API, align observed usage with the same billing period as the budget, sign it and publish securely. That provider collector is not in this repository.

## P23.06 — Bucket/resource mutation gate

- `sovereign policy check-bucket` performs and audits a `config_change` evaluation.
- `authorize_bucket_change` is the reusable pre-side-effect API. It evaluates currently enabled built-in and custom packs, persists evaluation/audit atomically and fails closed for DENY/WARN without explicit approval.
- `public-read` is denied by the baseline pack; private ACL is allowed subject to other installed policies.
- This repository has no object-storage provider/bucket mutation API. The CLI is a policy exercise and does not itself provision or mutate a bucket. Any future provider must call the use case immediately before every mutation; no prior ALLOW may be reused.

## P23.07 — Native artifact signature verification

- OCI references require `name@sha256:<64-hex>` and are verified with an operator-owned Cosign public key.
- Native `.sov` artifacts use `cosign verify-blob`. The artifact is streamed once to stdin while Sovereign computes its digest. The sidecar is opened without following symlinks and copied to a private temp snapshot before Cosign reads it, preventing sidecar path replacement during verification.
- Trust keys and Cosign binaries require root-managed, non-group/world-writable paths; process execution has bounded output and timeout.
- The verifier source is present; the real compiled Sovereign path still needs a service-identity integration test.

## P23.08 — Qualification and evidence

- `scripts/verify-runtime-p23-static.py` checks source contracts and applies migration 0062 to scratch SQLite state.
- `scripts/test-p23-evidence-signer.py` creates an ephemeral Ed25519 key, signs encryption/cost evidence, verifies signature bytes, rejects tampering, invalid expiry/schema/algorithm/resource ID and refuses overwrite.
- `scripts/test-p23-cosign.sh` runs a disposable OCI registry, signs/verifies a digest-pinned image, signs/verifies native blob input through stdin, and confirms tampering is rejected.
- CI includes a PostgreSQL service-backed test and the Cosign integration script.
- Pending: regenerate lockfile; `cargo fmt --check`; `cargo check --workspace --all-targets --locked`; complete Rust test suites; Clippy; `cargo deny`; run PostgreSQL and Cosign CI jobs; run compiled daemon/service identity integration tests for production DENY/WARN override, evidence trust/expiry, bucket authorization audit, native signature verification, and fail-closed dependency outages.

## Local verification in this environment — 2026-11-29

The following checks were actually executed in this environment:

| Check | Result | What it proves |
|---|---:|---|
| `scripts/verify-runtime-p23-static.py` | **130/130 passed** | Repository source/configuration contracts and migration 0062 scratch-SQLite checks |
| `scripts/test-p23-evidence-signer.py` | **11/11 passed** | Ed25519 signing/verification, tamper rejection, schema/context/expiry validation, overwrite protection and billing-window validation |
| Python syntax compilation for P23 scripts | **Passed** | The three P23 Python scripts parse/compile |
| `bash -n scripts/test-p23-cosign.sh` | **Passed** | Cosign integration shell script parses |
| TOML parsing | **3/3 passed** | Workspace, policy crate and Sovereign crate manifests parse |
| CI workflow YAML parsing | **Passed** | `.github/workflows/ci.yml` parses |
| P12–P22 regression scripts | **15/15 commands exited 0** | Prior-phase static/contract suites, P21 SQLite exercises, P22 signed-kit test and soak-budget fixture completed |

The cross-phase command log is stored at `artifacts/p23/cross-phase-verification.log`. A successful exit from a static verifier is not proof of Rust compilation or live infrastructure behavior; some phase scripts explicitly report runtime qualification as pending.

### Execution blockers and remaining acceptance gates

The environment does not contain `cargo`, `rustc`, `rustfmt`, Docker/Podman, `psql`, Cosign, OPA or Regorus CLI, and external DNS/network access is unavailable. `Cargo.lock` still does not contain `regorus`; therefore `cargo --locked` is known to fail until the lockfile is regenerated in a Rust-enabled, dependency-resolving environment. The lockfile was not hand-edited.

The following are **not** claimed complete or production-qualified:

1. Regenerate `Cargo.lock`, run `cargo fmt --check`, `cargo check --workspace --all-targets --locked`, all Rust tests, Clippy and `cargo deny`.
2. Run the PostgreSQL service integration test and validate privileges/statistics freshness against supported PostgreSQL versions. No MySQL catalog adapter is implemented.
3. Deploy an authoritative cloud/KMS encryption attestor and cost/billing collector; the repository supplies signed evidence contracts and an offline signer, not provider telemetry acquisition.
4. Run migration inventory against representative Git hosts and real multi-release repositories using pinned host keys; existing SSH `accept-new` behavior remains a TOFU risk until host-key pinning is integrated.
5. Connect `authorize_bucket_change` to a real object-storage provider mutator. The repository currently has no bucket provisioning/configuration API, so the CLI exercises the gate but cannot mutate a bucket.
6. Run the Cosign local-registry/native-blob integration job and a compiled Sovereign service-identity test. The source contains the verification path and CI job, but no live Cosign execution occurred here.
7. Run compiled daemon tests for DENY, WARN approval, audit atomicity, evidence expiry, worker-side re-evaluation and dependency outages.

**Overall assessment:** P23.01–P23.08 source work and local source-level/in-process Python verification are delivered. The phase is **not end-to-end production complete** until the lockfile/build and the above provider, bucket, PostgreSQL, Cosign and service-identity gates pass in CI/target infrastructure. Do not enable production policy enforcement as a qualified control before that evidence exists.
