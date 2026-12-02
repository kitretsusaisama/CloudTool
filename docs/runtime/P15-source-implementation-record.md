# P15 source implementation and qualification record

**Phase:** P15 — Preview Environments (F19 / T17 / G4)  
**Baseline:** P14 Developer Experience package  
**Status:** source implementation delivered; runtime and release qualification open

## Scope delivered

P15 introduces disposable pull-request and branch environments without
mutating the base application. The phase is implemented across the model,
job lifecycle, GitHub webhook integration, expiry/capacity management, CLI,
OpenAPI and operator documentation.

### 15.1 — model and policy

- `PreviewEnvironment`, `PreviewPolicy`, `PreviewSource`, `PreviewStatus`, and
  deterministic preview-name/hostname validation. Preview app rows are
  isolated from the default primary-app listing.
- Per-preview `with_secrets` consent is persisted independently from the base
  policy. Secret material is copied only for an explicit opt-in and destroyed
  during teardown.
- `failure_json` and `built_commit_sha` preserve operator-safe failure details
  and the exact source commit represented by an image.
- Preview hostnames inherit a verified wildcard/suffix domain's TLS and route
  policy. The parent verification token is not copied to the child row.
- A partial unique index permits one non-destroyed preview per base-app/branch.
  Atomic SQLite admission enforces `max_live`. Pending, building, live and failed
  previews consume capacity; destroying previews release the logical slot so a
  replacement can be admitted while idempotent cleanup proceeds.
- Every non-destroyed row must retain a finite expiry. Storage compare-and-set
  guards prevent synchronize, build, status and failure updates from reviving a
  `destroying` or `destroyed` preview. Inherited-domain insertion also checks
  that the preview is still non-terminal in the same SQL statement, preventing
  a late route insert after a close wins.

### 15.2 — convergent lifecycle

- Registered `preview.up`, `preview.down`, and `preview.reap` handlers.
- Preview deployment calls the shared deploy use case for the shadow app.
  Teardown drains the shadow, removes its exact route/domain, removes copied
  secrets, archives the shadow app, and then records `destroyed`.
- Branch builds require a configured Git source and OCI build engine; the
  handler checks out a requested commit in a private temporary directory,
  verifies the resolved SHA (including supported abbreviated SHA prefixes),
  rejects canonicalized build-context escapes, resolves the deploy key only for
  the configured repository, and records a digest-qualified image reference.
  The directory is removed on completion/error. Missing prerequisites fail
  closed; no placeholder image reference is manufactured.
- A synchronize that races a build cannot publish an image for the previous
  desired SHA. A close/teardown transition has precedence over later build or
  synchronize writes.

### 15.3 — GitHub PR lifecycle

- `pull_request` opened/reopened/synchronize/closed events are parsed separately
  from push events. PR events require an active HMAC secret and a valid signature
  even when ordinary push auto-deploy is disabled. Unknown PR actions are
  accepted and audited as ignored.
- Repository and base-branch authorization is checked against the app's stored
  Git source before inbox insertion or preview creation.
- The inbox binds `X-GitHub-Delivery` to the raw-body SHA-256. Reusing a delivery
  ID with different bytes is rejected. A prior inbox row without a linked job is
  retried through the idempotent lifecycle instead of being treated as complete.
- Stable `preview-up:<preview-id>:<sha>` and `preview-down:<preview-id>` keys
  deduplicate delivery retries and concurrent events.

### 15.4 — expiry, CLI and documentation

- `preview.reap` is scheduled every 900 seconds and processes at most 32 due
  previews per handler invocation. It enqueues `preview.down`; it does not
  directly remove resources or rows. Global priority is TTL-expired first,
  interrupted `destroying` rows past the recovery grace second, then oldest
  over-cap previews. Stuck pending/building records are persisted as
  `preview.stuck` failure reports and remain bounded by their finite TTL.
- An interrupted teardown is only re-enqueued after its prior job is terminal;
  timed-out/ambiguous or operator-parked jobs remain on the inspect/operator
  path. The retry idempotency key is anchored to the previous job ID, so a
  crash between queue insertion and updating the preview's job link reuses the
  same durable job instead of creating a duplicate.
- CLI policy/create/list/destroy flows include per-preview secret consent and
  versioned canonical dry-run payloads for mutating commands. Disable can queue
  teardown for all open previews.
- Updated OpenAPI preview DTOs, `llms.txt`, README and the source plan. The plan's
  original “Current state” section is now explicitly labeled as a historical
  pre-P15 baseline snapshot.

## Verification performed

The repository contains `scripts/verify-runtime-p15-static.py`, which performs
source-contract checks and applies the actual P15 preview migrations against an
isolated SQLite database. The latest run passes 67/67 source and SQLite checks.
It exercises the active-branch uniqueness constraint,
finite TTL triggers, structured-failure JSON check, per-preview boolean consent,
branch reopen after destroy, and capacity accounting that includes failed rows.

The integration suite adds Rust tests for the SQLite lifecycle contract,
including stale build/live publication, synchronize-vs-teardown precedence,
preview-domain insertion fenced by teardown state, and signed/unsigned PR
delivery handling. These Rust tests are source additions until they are
executed by CI.

## Explicit qualification boundary

The following have **not** been certified by the source/SQLite verifier:

1. Rust formatting, compilation, unit/integration tests, nextest and Clippy.
2. Live GitHub signature delivery and provider retry behavior.
3. A real configured Git provider checkout and credential lifecycle.
4. Real OCI image build/push and digest verification against a live registry.
5. Live Docker/container deployment, Caddy route/TLS behavior and teardown.
6. Daemon crash/restart at every checkpoint, concurrency/fault injection, and
   the scheduled reaper on a live host.

The Rust toolchain must be available to run `cargo fmt --all -- --check`,
`cargo check --workspace --all-targets --locked`, `cargo test --workspace
--locked`, the documented nextest profile, and `cargo clippy --workspace
--all-targets --locked -- -D warnings`. A staging host with a test GitHub
repository, disposable OCI registry and Docker/proxy stack is required for the
live acceptance tests.

**Release verdict:** P15 source implementation is delivered. It is not
production-accepted until the Rust CI matrix and live environment gates above
pass.
