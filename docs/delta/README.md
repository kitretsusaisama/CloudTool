# Delta Grade — Design Artifacts (NOT operational)

> **Status: design reference only.** Nothing in this directory is wired into the
> build, the test suite, or `.github/workflows/`. The operational gates are
> `cargo fmt/clippy/test/audit` (see `README.md` and `.github/workflows/ci.yml`).
> These files capture the 18-month Delta Grade program plan as reviewable
> artifacts so the work can be adopted incrementally, each piece validated
> against the real toolchain before it is promoted into the repo root.

## Why these are not in `.github/workflows/` or `crates/`

An earlier attempt at this program placed these directly into the live tree.
That broke the workspace in several concrete ways, all of which have been
reverted (`git log --oneline` around this commit):

- `Cargo.toml` gained `optional = true` under `[workspace.dependencies]`, which
  Cargo rejects outright — **the whole workspace failed to build**.
- `.cargo/config.toml` gained `-Z deterministic` (nightly-only; the pinned
  toolchain is stable 1.85) and a global `-C panic=abort` (incompatible with
  `cargo test` — it aborts the test harness and zeroes the 579-test suite).
- `deny.toml` gained `[supply-chain]` / `[crypto]` sections and a `vex` key that
  cargo-deny does not parse — CI's `cargo deny check` would fail.
- `ci.yml` (a real, passing workflow) was overwritten with one that targets
  self-hosted runners, HSMs, and a `sovereign delta` subcommand that do not
  exist; on GitHub it would queue forever.
- The Prusti/Creusot contract files used invented APIs (`prusti_contracts`,
  `creusot_contracts`, `kani` harnesses) that do not compile on stable Rust and
  were not referenced by any `mod` — they would have broken the build the
  moment they were wired in.

The lesson recorded here is deliberate: **the passing suite is the source of
truth.** Design artifacts live in `docs/` until a real toolchain validates them
behind a feature flag, and every promotion must keep the suite green.

## Contents

| Path | What it is | What promotion requires |
| --- | --- | --- |
| `ci/slsa-reproducible.yml` | SLSA Level 4 hermetic build + reproducibility + threshold signing pipeline (draft) | A working `nix` + `flake.nix` on a self-hosted runner; real `sovereign delta` CLI or removal of those steps; cosign/HSM provisioning |
| `ci/formal-verification.yml` | Prusti / Creusot / Kani pipeline (draft) | Toolchains that actually install on CI (`prusti-dev`, `creusot`, `kani-verifier`); contracts that compile; nightly pinning |
| `ci/security-testing.yml` | cargo-audit/deny/geiger/fuzz/mutants matrix (draft) | Replace overlapping jobs with the existing `security-audit.yml`; add `cargo-fuzz` targets and `cargo-mutants` thresholds that run today |
| `ci/integration-chaos.yml` | chaos + HA failover lab (draft) | A real multi-node test environment and the `sovereign delta chaos` surface |
| `ci/compliance-evidence.yml` | BSI C5 / EUCS / SOC 2 evidence pack generator (draft) | Controls mapping content; signer keys; auditor agreement on pack format |
| `ci/capacity-forecasting.yml` | ML forecasting with formal bounds (draft) | A `sovereign-ml` crate; models that train in CI budget |
| `formal-verification/*.rs` | Prusti/Creusot contract sketches for `StoragePort`, `RuntimePort`, backup/rollback invariants (draft) | Ported into `#[cfg(feature = "formal")]` modules with the real property syntax of a tool that compiles on the pinned toolchain |
| `nix/flake.nix` | Hermetic-build flake sketch (invalid as written) | Fixed against real `nixpkgs` + `rust-overlay` inputs; must `nix flake check` before use |

## Recommended real path (Delta Grade Phase 0, revised)

What can be executed *today*, against the real toolchain, keeping the suite
green at every step — **all five now delivered**:

1. ✅ **Supply-chain hardening that already works** — `cargo deny check` and
   `cargo audit` run in the `ci.yml` lint job (honoring `.cargo/audit.toml`),
   with `security-audit.yml` re-running the advisory scan on a weekly
   schedule. No new runners needed.
2. ✅ **SBOM generation** — the `sbom` job in `release.yml` runs
   `cargo cyclonedx`, validates the output, and publishes it as
   `sovereign.cdx.json` on every `v*` tag.
3. ✅ **Fuzz targets for parsers** — `cargo-fuzz` harnesses behind `fuzz/`,
   which carries its own empty `[workspace]` table so it stays out of the
   workspace and `cargo test --workspace` keeps passing on stable. Three
   targets (`inspect_sov`, `validate_sov`, `manifest_json`) over the
   untrusted `.sov` path and the manifest schema, seeded corpus, plus
   `.github/workflows/fuzz.yml` running them weekly. 3 × 100k executions
   completed with 0 crashes; the workspace suite stayed at 612 passing.
4. ✅ **Property tests** for backup/rollback and auth invariants via
   `proptest` as a dev-dependency — `ttl_proptest`, `rbac_scopes_proptest`,
   `deployment_fsm_proptest`, `retention_proptest`, all compiling and
   passing on stable.
5. ✅ **Crypto review** — `docs/delta/crypto-inventory.md` documents the
   primitives actually in use (`age` X25519, chacha20poly1305, argon2id,
   SHA-256 token hashing) and the migration plan; `aws-lc-rs`/`ml-kem`
   integration remains a deliberate, separately-reviewed change, not a
   dependency-list edit.

Each of these produced a green commit. The speculative workflows here are kept
only so the full plan remains visible for review.
