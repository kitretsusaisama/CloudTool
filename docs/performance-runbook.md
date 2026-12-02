# Performance and scale runbook (P20 / F24)

This runbook covers the P20 operator surfaces and the qualification jobs. P20
source implementation does not by itself mean the performance gates have run
on a qualified host. Never run the destructive soak on a production machine.

## Inspect footprint

```sh
sovereign doctor --format json
sovereign db size --format json
```

The footprint reports the main database file, WAL, page size/count, free-list
pages, configured SQLite cache, temporary-store mode, and WAL checkpoint
threshold. `sovereign_db_size_bytes{kind}` reports `main`, `wal`, and
`freelist`; `sovereign_process_rss_bytes` is populated on Linux. Freelist pages
are reusable by SQLite but remain in the database file until compaction.

## Compact the database

```sh
sovereign db compact --yes
```

Compaction is an offline maintenance operation. The command refuses when the
configured daemon endpoint responds or when live jobs exist. It creates a
`VACUUM INTO` candidate, checks integrity and foreign keys, compares every
table's row count, applies owner-only permissions, fsyncs the staged file,
retains a rollback hard link, and publishes the candidate. Preserve the
rollback file until the daemon has restarted and application health has been
verified. Keep a tested DR bundle before compaction; compaction is not a
backup.

## Read and export the append-only audit ledger

```sh
sovereign audit list --since 2026-01-01T00:00:00Z --limit 100 --json
sovereign audit export --since 2026-01-01T00:00:00Z --until 2026-02-01T00:00:00Z --out audit.jsonl
```

The export is JSON Lines in ascending immutable row-ID order. It captures an
upper row ID before paging, so events appended while export runs do not extend
the export indefinitely. File output is staged with mode `0600`, fsynced and
published without overwriting an existing path. Audit events are never pruned
by this feature. Store exported evidence under the site's retention and
access-control policy.

## Run performance gates

Pull requests run the route inventory and 100k audit query storage benches, plus
a real child-process boot benchmark. The nightly workflow adds 10k routes,
1M audit events, and 100k deployment-history list rows:

```sh
cargo bench --locked -p sovereign-storage-sqlite --bench route_derive
cargo bench --locked -p sovereign-storage-sqlite --bench audit_query
cargo bench --locked -p sovereign-storage-sqlite --bench deployment_list
cargo run --release -p sovereign -- bench boot --iterations 50
```

The deployment-list benchmark supports `P20_DEPLOYMENT_ROWS` between 100,000
and 1,000,000. The route and audit benches expose equivalent environment
variables; see their source for accepted ranges and the current gates.

The dedicated `perf-deploy` workflow runs 20 deployments of a locally cached,
digest-pinned image no larger than 10 MB on the self-hosted
`sovereign-perf-docker` runner. Configure the benchmark app/image repository
variables and the daemon-unlock passphrase secret only for that isolated
runner. The image must already be present locally under the exact immutable
digest; cold image acquisition is deliberately excluded from the timed loop.
The benchmark app is destructively redeployed 20 times and must never be a
production app.

## Run the 72-hour disposable-host soak

Use only a dedicated, disposable Linux qualification host with systemd, ten
pre-created active apps, zero live jobs, the real metrics endpoint, and a
built scenario driver. This test deliberately kills/restarts the daemon and
restarts the configured container runtime.

```sh
sudo SOAK_CONFIRM_DISPOSABLE_HOST=YES \
  SOAK_SCENARIO_DRIVER=target/release/sovereign-soak-driver \
  SOAK_RUN_ID=p20-qualification-2026-11-24 \
  scripts/soak-control.sh start

sudo scripts/soak-control.sh status
# After the systemd unit has exited:
sudo SOAK_ARCHIVE_OUT=/var/tmp/p20-evidence.tar.gz \
  scripts/soak-control.sh collect
```

The five-minute idle CPU/RSS preflight is outside the 72-hour timer. Collection
refuses a running service and publishes the evidence archive atomically without
overwriting an existing file. Check the resource-budget verifier before
accepting the run:

```sh
python3 scripts/check-soak-resource-budgets.py --help
```

A successful script exit is necessary but not sufficient: retain systemd
journal output, daemon logs, metrics, app health results, fault records, and
host configuration with the release evidence.

## Current qualification status

Static P20 checks and deterministic resource-budget fixtures pass in the
source environment. Rust builds/tests, actual SQLite performance benches,
Docker warm-deploy timings, and the live 72-hour systemd soak must run on a
qualified runner. The production SQLite file pool remains at one connection;
the four-reader candidate is not enabled until the eight-reader/one-writer
contention suite passes.
