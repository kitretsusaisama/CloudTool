# P13 Source Implementation Record

**Status:** implementation source delivered; production qualification open  
**Plan:** [`../plans/features/13-observability-release.md`](../plans/features/13-observability-release.md)

## Delivered source

| Area | Implementation | Remaining acceptance evidence |
|---|---|---|
| P13.1 readiness | `/health` liveness, store/engine-backed `/readyz`, readiness-gated systemd notification/watchdog | Compile and run under systemd; inject storage and process faults |
| P13.2 metrics | Store-backed job/schedule/outbox/fleet/certificate/proxy metrics; bounded labels and closed metric registry | Compile; scrape a running daemon and validate metric values against database state |
| P13.3 benchmarks | Real child-process CLI, SQLite-backed engine, route reconciliation and state-transition benches; absolute budgets and drift checker | Run on a stable host; record measured baselines with a real 40-character commit |
| P13.4 soak | Fail-closed 24-hour harness; SIGKILL/restart and Docker restart scenarios; app health through Caddy; journal, metrics, row-count and readiness evidence | Build driver and execute on a configured disposable Linux host for 24 hours |
| P13.4 scenario driver | `sovereign-soak-driver` verifies duplicate deploy identity, durable deploy success, approval-gated cancellation, and actual retention execution | Rust compile/test and scenario run on the disposable host |
| Protocol surface | Version metadata and inclusive `min_protocol..=protocol` compatibility checks | Workspace compatibility tests and release-manifest integration qualification |

## Local checks executed for this source package

- `scripts/verify-runtime-p13-static.py`: **PASS** — 54 metric macro call sites, 12 operational metric families, 7 benchmark gates, and soak/release source invariants.
- `scripts/verify-runtime-p12-static.py`: **PASS** — 55 P12 source checks.
- `scripts/verify-runtime-p12-sqlite.py`: **PASS** — 5 SQLite exercises.
- `bash -n scripts/soak.sh scripts/bench-record.sh`: **PASS**.
- Python verifier compilation: **PASS**.
- YAML parsing for CI and soak workflows: **PASS**.

These checks are not substitutes for compiling or executing Rust. This environment
has no `cargo`, `rustc`, `rustfmt`, or `clippy-driver`; therefore Rust build,
unit/integration tests, Clippy, and benchmark execution have not been verified.
No live systemd/Docker fault injection or 24-hour soak has been run. Benchmark
measurements and release sign-offs remain intentionally unset.

## Disposable soak host configuration

The soak runner is destructive. It must run only on a dedicated disposable host
and requires `SOAK_CONFIRM_DISPOSABLE_HOST=YES`. The target app is constrained by
the driver to an active `dev` app named with the `soak-` prefix and using `pull`
deploy mode. The runner redeploys the app's previously stored image reference.

Configure these workflow variables/secrets on the dedicated runner:

- `SOVEREIGN_SOAK_API_URL`: local daemon HTTP base URL.
- `SOVEREIGN_SOAK_DB_PATH`: exact live SQLite database path.
- `SOVEREIGN_SOAK_SERVICE`: daemon systemd unit.
- `SOVEREIGN_SOAK_APP`: name of the disposable `soak-*` dev app.
- `SOVEREIGN_SOAK_APP_URL`: unauthenticated 2xx health endpoint routed through Caddy.
- `SOVEREIGN_SOAK_DOCKER_SERVICE`: container runtime systemd unit.
- `SOVEREIGN_SOAK_METRICS_TOKEN`: bearer token allowed to read `/metrics`.
- `SOAK_CONFIRM_DISPOSABLE_HOST`: secret whose exact value must be `YES`.

The self-hosted runner also needs `curl`, `jq`, `sqlite3`, `systemctl`,
`journalctl`, `sha256sum`, a working Docker daemon, and a stable Rust toolchain.
The workflow builds `target/release/sovereign-soak-driver` from the checked-out
source before starting the run. The scenario driver opens the existing database
without migrations; the soak continuously asserts that the schema version does
not change.

Do not mark P13 production-accepted until Rust CI is green, baselines are
measured on a stable host, the live fault-injection suite passes, the 24-hour
soak evidence is complete, and engineering/operations/security sign-offs are
recorded in `docs/release-evidence.md`.
