# Runtime source provenance and baseline

## Purpose

This document binds the current implementation programme to the exact source
archives supplied for review. It is an inventory record, not a claim that the
archives compile, pass their tests, or are free of vulnerabilities.

## Source boundary

| Archive | Product responsibility | Required treatment |
|---|---|---|
| `Cloud.zip` | Sovereign control plane/orchestration | Remains the owner of desired state, applications, jobs, deployments, policy, identity, audit, fleet and recovery |
| `kiri-main.zip` | Kiri-derived container execution foundation | Becomes a maintained Sovereign-owned runtime implementation with applicable third-party license obligations preserved |

Docker Engine is not a required runtime target in the intended architecture. OCI images and registry interoperability remain required. Docker CLI/Engine compatibility is not the internal runtime domain model.

## Exact archive identity

The machine-readable record is [`source-provenance.json`](source-provenance.json).

| Source | SHA-256 |
|---|---|
| Cloud.zip | `ddf9093577195af29cc96fc42038a5821025f42514a322350a0dc1a2d315bd86` |
| kiri-main.zip | `16244f586d0f192c2f3d280609d04a3586eb5477bd367dd646e4012a37e27c08` |

The Kiri archive does not include Git metadata. Its exact upstream commit is therefore **not established** by this archive. Before importing code into a maintained fork, record the upstream remote, exact commit SHA, tag/release if applicable, and a file-level comparison between that revision and this archive.

## Static inventory

The audit script [`scripts/runtime-source-audit.py`](../../scripts/runtime-source-audit.py)
computes archive hashes and static inventory without extracting or executing
archive contents. In this snapshot:

| Metric | Cloud.zip | kiri-main.zip |
|---|---:|---:|
| ZIP entries (including directory entries) | 2,073 | 580 |
| Regular files | 2,073 | 518 |
| Rust source files | 315 | 164 |
| Nonblank Rust lines | 104,045 | 93,845 |
| Textual test attributes (approx.) | 1,361 | 954 |

Test-attribute counts are lexical estimates; they do not equal discovered,
compiled or passing tests.

## Reproduction

From the repository root, run:

```sh
python3 scripts/runtime-source-audit.py \
  --sovereign /path/to/Cloud.zip \
  --kiri /path/to/kiri-main.zip \
  --output docs/runtime/source-provenance.json
```

Review any `suspicious_entries` or `source_read_errors` before treating the
report as complete. Keep the original ZIPs in an immutable evidence store or
artifact repository; do not rely on a mutable filename as source identity.

## License and attribution controls

The uploaded Kiri repository declares Apache-2.0. Its source tree also
contains third-party notices and a separate GPL-2.0-only guest Linux kernel
source offer. The Kiri product name and logo are not granted by the Apache
license. Preserve all applicable license texts, NOTICE entries, kernel source
offers and modification notices. Legal review is required before external
redistribution of a derivative release.

## Build and test baseline status

The current execution environment has no `rustc` or `cargo` executable.
Therefore the baseline is **source-inventoried, not build-verified**. The next
CI gate must run the pinned toolchain on supported Linux distributions and
record:

- `cargo fmt --all -- --check`;
- `cargo check --workspace --all-targets`;
- `cargo test --workspace`;
- `cargo clippy --workspace --all-targets -- -D warnings`;
- `cargo deny check` (or the repository's locked dependency policy command);
- Kiri Linux-host integration tests on a dedicated disposable host/VM;
- Kiri regression, stress, lifecycle, network and image tests;
- Sovereign migration-upgrade, deployment, backup/restore and orchestration integration tests.

No command above is reported as passed by this source inventory task.
