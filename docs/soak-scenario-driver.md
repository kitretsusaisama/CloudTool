# P13 Soak Scenario Driver

The repository-owned driver is built as:

```sh
cargo build --locked --release -p sovereign --bin sovereign-soak-driver
```

The default executable path used by `scripts/soak.sh` is
`target/release/sovereign-soak-driver`. The driver opens the same SQLite file
provided through `DB_PATH` and submits durable jobs to the daemon's normal job
queue; it does not fake job state or run a dry-run implementation.

Invocation:

```text
sovereign-soak-driver run-cycle --app <disposable-dev-app> \
  --idempotency-key <unique-key> --json
```

The target app must exist, be `dev`, be `active`, use `pull` deploy mode, have a
previously deployed image reference, and have a name beginning with `soak-`.
These restrictions are intentional: the driver redeploys that image, so the
operator must register a dedicated disposable app, not point the soak at an
ordinary development or production service.

Each cycle performs three real job-path checks:

1. Submit a deployment using a unique idempotency key, submit it again with
   the identical key and payload, assert both submissions return the same
   persisted job ID, then wait for the daemon's deployment handler to settle
   successfully.
2. Submit an approval-gated disposable job and cancel it before approval.
   The driver requires the durable state transition to `cancelled`; it does
   not race a worker or cancel an operator-owned job.
3. Submit `retention.prune` through the normal queue, wait for its registered
   handler to succeed, and require the durable result to contain a numeric
   `removed` count.

The driver prints one JSON object containing the required boolean evidence
fields and a retention count. It does not print job IDs, tokens, private
payloads, or raw credentials. It exits non-zero on any failed operation.

This repository-owned driver removes the previous external-driver dependency,
but it does not qualify a soak by itself. The 24-hour run still requires a
separately provisioned disposable Linux host, an explicitly confirmed
systemd-managed Sovereign daemon, the configured disposable app and Docker
runtime, and collected run evidence.
