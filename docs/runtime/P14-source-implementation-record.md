# Sovereign P14 — Developer Experience implementation record

**Phase:** P14 — Developer Experience (F18 / T16 / G4)  
**Baseline:** Sovereign P13 Observability & Release Qualification source package  
**Status:** Source implementation delivered; Rust and live-runtime acceptance remain open.

## Scope and authoritative plan

This implementation follows `docs/plans/features/14-developer-experience.md`. It does not introduce a new product direction or invent an HTTP deploy-submit route. P14 is delivered across the four plan tracks:

1. Structured deployment failure reports, `sovereign explain`, and `deploy --watch`.
2. A daemon-free `sovereign dev` local process loop.
3. A reproducible contributor test loop using nextest, CI partitioning, and explicit upgrade checks.
4. Shared CLI/API error taxonomy and versioned dry-run payloads.

## P14.1 — Failure reports, explain, and watch

- Added a closed `FailureCode` / `DeployStep` vocabulary and a bounded `FailureReport` with retry classification, operator message, remediation hint, and optional upstream detail.
- Added SQLite migration `0041_failure_report.sql`, linking deployments to jobs with `ON DELETE SET NULL` and storing validated JSON failure reports.
- Deployment row decoding now surfaces missing/malformed migration fields and invalid report JSON rather than silently dropping them.
- Failure-report serialization and fallback persistence errors are propagated; a report is not treated as delivered if both persistence paths fail.
- Runtime diagnostics are redacted against active app-secret values before persistence. Redaction includes short non-empty values; diagnostic text is capped.
- The daemon deploy handler records a single `resolved` checkpoint, passes a fence-bound progress writer into the deploy use case, and records subsequent step checkpoints. The bounded history carries monotonic `elapsed_ms` receipts (measured with `Instant`) plus wall-clock timestamps for compatibility/inspection. A reclaimed job adds the previous elapsed offset so the progress timeline does not move backwards.
- `deploy --watch` prints only previously unseen history entries and reports durations from monotonic receipts when present. Existing checkpoint rows without `elapsed_ms` remain readable through a compatibility fallback.
- Added `sovereign explain <deployment-id|job-id> [--json]`, with strict UUID parsing, bidirectional deployment/job resolution, and explicit storage-error reporting.
- Deployment CLI output and the dashboard DTO/OpenAPI schema expose the structured failure and linked job ID.

## P14.2 — Daemon-free `sovereign dev`

- Added configuration-first command resolution from `app.yaml`, command override, and framework metadata.
- Runs local build/application child processes without Docker, Caddy, or the Sovereign daemon. Secrets are injected only into the child environment from an unlocked local vault; dry-run output and `Debug` output expose environment keys rather than values.
- Child stdout/stderr and command display are secret-redacted, including short secret values.
- Adds loopback health probing, 300 ms watcher debounce, ignored generated/vendor directories, watcher error propagation, and restart behavior.
- Unix children are isolated in a process group and terminated with SIGTERM, a five-second grace period, then SIGKILL. Windows cleanup uses `taskkill /T /F`.
- Ctrl+C can interrupt both active-process waits and idle waits for a file change.
- Includes source-level/unit regressions for secret redaction, path filtering, health path validation, environment protection, and process-group cleanup. These Rust tests have not been executed in this environment.

## P14.3 — Contributor loop and CI

- Added `.config/nextest.toml` with a bounded default profile and a quick profile excluding Docker/runtime E2E tests.
- Added `scripts/dev-check.sh`, with explicit nextest requirement, per-step timing, and full storage coverage/upgrade checks under `--full`.
- Updated GitHub Actions with format, workspace check, mandatory unsharded workspace tests, Clippy, benchmark verification, four nextest slices, the contributor full loop, the SQLite upgrade drill, and prebuilt cargo-deny/cargo-audit installation.
- Added `CONTRIBUTING.md` with local commands, CI parity, and invariants; README Development points to it.

## P14.4 — Unified errors and canonical dry-run

- Added a shared `AppError` code/retryability contract for CLI JSON errors and RFC 9457 HTTP Problem Details.
- Added middleware to normalize legacy daemon error responses into `application/problem+json` with stable code, retryability, status, and request instance.
- Updated validation output to use the common code/hint shape.
- `--dry-run --json` includes a versioned request object. Deployment uses `transport: "local"` and `operation: "deployment.submit"` because the inspected API has no deploy-submit HTTP endpoint. Other local mutations are labeled as local operator previews; no fictional route is emitted.
- `crates/sovereign/llms.txt` documents `dev`, `explain`, and `deploy --watch`.

## Source verification executed

The following checks are source/contract checks only. They are not substitutes for Rust compilation or runtime execution.

- `scripts/verify-runtime-p14-static.py` — static source and SQLite migration contract checks.
- `scripts/verify-runtime-p13-static.py` — P13 observability/release source regression checks.
- `scripts/verify-runtime-p12-static.py` and `scripts/verify-runtime-p12-sqlite.py` — P12 provider source/SQLite regression checks.
- `scripts/verify-runtime-p11-static.py` — P11 static regression checks.
- Python syntax compilation for the P14 verifier.
- YAML parse for `.github/workflows/ci.yml` where PyYAML is available.
- JSON parse for `crates/sovereign/openapi.json`.
- ZIP integrity validation after packaging.

## Acceptance gates still required

This environment does not have `cargo`, `rustc`, `rustfmt`, or `clippy`. Therefore the following have **not** been executed here:

1. `cargo fmt --all -- --check`
2. `cargo check --workspace --all-targets --locked`
3. `cargo test --workspace --locked`
4. `cargo nextest run --workspace --locked --profile default`
5. `cargo clippy --workspace --all-targets --locked -- -D warnings`
6. `./scripts/dev-check.sh --full`
7. Live `sovereign dev` tests against representative FastAPI/Node/Rust applications, watcher restart under rapid writes, Ctrl+C, forced daemon death, and no-orphan process-tree checks.
8. End-to-end deployment tests proving a 404 produces `healthy` / `health_status`, timeout produces `healthy` / `health_timeout`, both persist through SQLite, and both resolve by either deployment or job ID.
9. CLI/API error-envelope parity tests against a running daemon.
10. Clean CI execution and the configured benchmark/upgrade gates.

**Acceptance statement:** P14 source implementation is packaged. P14 is not production-accepted until all Rust CI checks and the live process/deployment/API tests above pass on a qualified host.
