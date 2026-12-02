# Contributing to Sovereign

Thank you for contributing to Sovereign! Sovereign is a modern, single-binary, self-hosted deployment platform engineered with rock-solid invariants.

## Development Workflow

### Prerequisites
- Rust 1.85+ (MSRV)
- `cargo-nextest` (required by the contributor inner loop)
- Docker (optional for local dev; `sovereign dev` does not require Docker)

### Inner Loop (`scripts/dev-check.sh`)
Before pushing changes or submitting a PR, run the local verification suite:
```bash
./scripts/dev-check.sh
```
Or for full verification including the storage coverage gate:
```bash
./scripts/dev-check.sh --full
```

### Nextest Profiles
The repository defines two `cargo nextest` profiles in `.config/nextest.toml`:
- `quick`: skips tests whose names match Docker/runtime end-to-end patterns. This is the contributor inner loop:
  ```bash
  cargo nextest run --workspace --locked --profile quick
  ```
- `default`: runs the full test suite with a 60-second slow warning and termination after three slow periods:
  ```bash
  cargo nextest run --workspace --locked --profile default
  ```

CI also executes an unsharded `cargo test --workspace --locked` run and a four-way nextest partition. The unsharded run is deliberate: partitioning is a speed optimization, not a substitute for the canonical workspace command.

### Local Dev Loop (`sovereign dev`)
To develop an application without running a daemon or Docker:
```bash
sovereign dev
```
`sovereign dev` parses `./app.yaml`, optionally injects secrets from an unlocked local vault, runs `build_cmd`, starts your app, and watches for file changes with debounced auto-reload. It does not start or depend on the Sovereign daemon, Docker, or Caddy. Child process groups are terminated on restart and shutdown; output redaction applies to build and application output.

## Engineering Invariants & Rules

1. **One Sub-phase per Commit**: Keep changes atomic and well-factored according to the feature implementation plans.
2. **Strict Metric Cardinality**: Never interpolate dynamic identifiers (such as user IDs, app IDs, or error strings) into Prometheus metric labels.
3. **No Secrets in argv or Logs**: Pass sensitive credentials via environment variables or stdin. Secret values must be redacted from all outputs.
4. **Append-Only Auditing**: Every mutating action records an audit row in the same transaction.
5. **Zero Clippy Warnings**: All code must pass `cargo clippy --workspace --all-targets -- -D warnings`.
6. **Documentation Integrity**: CLI commands belong in `crates/sovereign/llms.txt`; only HTTP routes belong in `openapi.json`. Do not invent an API route to make a CLI operation appear remotely callable.
7. **No swallowed watcher failures**: file-watch registration and event-stream errors must be surfaced; an apparently running dev loop must not silently stop reloading.
8. **Deployment evidence**: `deploy --watch` consumes durable checkpoint history. Every recorded step is printed at most once, even when several transitions happen between polls.
9. **Failure report durability**: failed deployment reports must be persisted or the command must report a persistence failure. Never silently drop the diagnostic.
10. **Canonical dry-run**: dry-run previews are versioned JSON requests. Use an API transport only when a real endpoint exists; otherwise declare `transport: local`.

