# Sovereign Disaster Recovery Runbook (.sovdr)

**Scope:** Whole-host export/import (F22 / P18). This is a deliberate operator
recovery workflow, not replication, online migration, or automatic failover.
The `.sovdr` file contains an authenticated age scrypt encrypted `tar.zst`
payload. Its manifest binds member paths, types, sizes and SHA-256 digests.
All members are verified before the format crate exposes any member to the CLI.

## Recovery objectives and boundaries

- **RPO:** the interval between successful exports. A backup records the source
  `data_epoch`; exports do not increment the epoch. Live exports are explicitly
  marked and are not guaranteed to represent one instant.
- **RTO:** import duration plus configuration review, daemon start, route
  reconciliation, container-image pulls, DNS/certificate work and application
  health verification. Measure this on the actual target platform; do not
  infer it from archive creation time.
- Included: SQLite state snapshot, portable age master identity unless
  `--no-key` is explicit, and optional daemon config, backup sink snapshots,
  and declared application volumes. Backup inclusion is optional only when the
  source database has no durable backup rows; if it has backup rows, export
  refuses to create a bundle with dangling backup references unless
  `--include-backups` is set. Volume inclusion remains optional; without it,
  imported mount paths still refer to the source configuration and must be
  reviewed/recreated on the target before starting affected apps.
- Not included: external DNS state, Caddy certificate/cache state, Docker/OCI
  image layers, system logs, external databases/services, host firewall state,
  cloud credentials, or provider-side network configuration. Reinstall/pull
  images and restore those dependencies through their own procedures.
- `--no-key` intentionally makes encrypted app secrets unrecoverable from this
  bundle unless the same master identity is independently available. Treat it
  as a controlled exception, not a normal backup mode.

## Operator prerequisites

1. Keep the DR bundle passphrase separate from the source host login/master-key
   passphrase. Use a password manager or a sealed offline recovery process.
   Do not put either passphrase on a command line, in shell history, or in a
   ticket. `SOVEREIGN_DR_PASSPHRASE` and `SOVEREIGN_PASSPHRASE` are supported
   for automation; interactive hidden prompts are preferred for operators.
2. Ensure the restore host has the intended Sovereign binary version, a fresh
   storage path, sufficient disk, the required container runtime, and network
   access to the image registry and dependency services.
3. Keep at least one encrypted bundle off the source host. A bundle stored only
   on the host being protected is not a disaster-recovery copy.
4. Perform periodic restore drills on disposable hosts. Record bundle bytes,
   export/import duration, source and target binary versions, schema and epoch,
   app health, and the evidence location in `docs/release-evidence.md`.

## Export procedure

First preview the members and their estimated sizes. This performs read-only
discovery; it does not run `VACUUM INTO` or create an output bundle:

```sh
sovereign --dry-run dr export \
  --out /secure-backups/sovereign-host.sovdr \
  --include-config --include-backups --include-volumes
```

Stop the daemon and settle or explicitly account for queued, running, and
awaiting-approval jobs. Export checks a TCP connection to the configured daemon
listen address and scans durable job rows. Either signal marks the host live.
A live host is refused by default. Only use `--allow-live` after accepting
that the database snapshot and changing app volumes may not share one instant;
the manifest and audit payload will state that the export was live.

```sh
sovereign dr export \
  --out /secure-backups/sovereign-host.sovdr \
  --include-config --include-backups --include-volumes
```

The command requires the source master-key passphrase and a separate DR bundle
passphrase. It snapshots SQLite with `VACUUM INTO`, stages the bare age
identity only inside the encrypted bundle, then publishes the `.sovdr` file
without overwriting an existing path. A `backup_set(scope='dr')`, one artifact
per member, and `BACKUP_CREATE` audit event are recorded. If the DB record/audit
step fails after publication, inspect the reported error and reconcile the
artifact and backup-set record before deleting anything manually.

The exporter's free-space check uses a conservative 2x member estimate plus
64 MiB. The compressed intermediate and final encrypted artifact are staged on
the output filesystem. Configure `SOVEREIGN_DR_MAX_VOLUME_MB` to a value from
1 to 16384 (default 4096 MiB) when application volumes are included.

For a host with no available master identity, export fails unless the operator
explicitly chooses `--no-key`. The resulting manifest records the omission.

## Verify and inspect

Copy the bundle off-host, protect it as sensitive data, then verify it without
extracting members to a target path:

```sh
sovereign dr inspect /secure-backups/sovereign-host.sovdr
```

A wrong passphrase is reported distinctly from authenticated-payload tampering.
The command lists source version/protocol/target, schema version, data epoch,
live marker, key presence, inventory, and per-member hashes/sizes. Do not treat
`inspect` as a substitute for a restore drill.

## Import procedure

Import is allowed only when the destination DB is absent or an empty regular
file. The target master-key file must be absent. Backups, configuration, and
volumes are preflighted for conflicts; symlink destinations are refused.
Migrations are not run by the import path. A bundle newer than this binary is
refused before publication.

Preview first (the import dry-run authenticates the bundle, opens its database
without applying migrations, compares schema/epoch/inventory, checks required
backup and volume members, validates volume tar entries into private scratch
space, checks conflicts, and validates the portable identity):

```sh
sovereign --dry-run dr import /secure-backups/sovereign-host.sovdr \
  --db /var/lib/sovereign/sovereign.db \
  --master-key-path /var/lib/sovereign/master.key \
  --config-root /etc/sovereign \
  --backup-dir /var/lib/sovereign/backups \
  --volumes-root /opt/sovereign/apps
```

Then perform the import with the same options. If existing config or volume
directories are intentionally being replaced, add `--force-config` and/or
`--force-volumes` after reviewing the target paths. Backups and the key are
never overwritten.

```sh
sovereign dr import /secure-backups/sovereign-host.sovdr \
  --db /var/lib/sovereign/sovereign.db \
  --master-key-path /var/lib/sovereign/master.key \
  --config-root /etc/sovereign \
  --backup-dir /var/lib/sovereign/backups \
  --volumes-root /opt/sovereign/apps
```

The DR passphrase decrypts the outer bundle. If a master identity is included,
the target's local `SOVEREIGN_PASSPHRASE` (or hidden prompt) re-wraps that
identity before writing it mode `0600`. The export passphrase is never
persisted. External member files are installed before the database; the DB is
the commit marker. On a failed commit, installed external members are rolled
back where possible. Preserve and inspect any `.sovdr-rollback-*` paths after
a reported rollback failure; do not blindly delete them.

The first restore audit event (`BACKUP_RESTORE`, actor `system`) is appended to
the staged restored DB before publication. The restore itself cannot be audited
inside the destination DB before that DB exists. Imported jobs remain durable
but are not automatically resumed.

After import:

1. Review `/etc/sovereign/sovereign.toml`, secrets providers, and host-specific
   paths. Verify master-key unlock and decrypt an application secret.
2. Start the daemon: `sudo systemctl start sovereign-daemon` (or use the
   deployment's configured unit).
3. Run `sovereign doctor --level basic` and investigate every failure.
4. Reconcile Caddy/Nginx routes and verify app/domain inventory and each app's
   health URL. Re-pull container images as required.
5. Verify DNS, TLS certificates, external services, backup sink files, volumes,
   and audit record. Keep the original encrypted bundle until sign-off.

## Refusal and error-code matrix

| Code | Meaning / operator action |
|---|---|
| `dr_host_live` | Daemon TCP probe or active durable jobs indicate activity; stop/quiesce or explicitly accept `--allow-live`. |
| `dr_job_scan_failed`, `dr_job_scan_truncated` | Quiescence cannot be proven; repair storage/query or reduce backlog before export. |
| `dr_wrong_passphrase` | DR passphrase does not unlock the bundle; retrieve the correct secret. |
| `dr_tampered`, `dr_bundle_invalid`, `dr_unknown_schema` | Bundle authentication, contents, or format is invalid/unsupported; do not import it. |
| `dr_target_not_fresh` | Target DB is not absent/empty; choose a fresh path/host. |
| `dr_target_key_exists` | Target key path already exists; do not overwrite it during recovery. |
| `schema_too_new` | Bundle DB requires a newer binary; use a compatible/newer release, never downgrade the DB. |
| `dr_schema_mismatch`, `dr_epoch_mismatch`, `dr_inventory_mismatch` | Manifest metadata differs from the authenticated DB; quarantine the bundle for investigation. |
| `dr_backup_member_mismatch`, `dr_backup_member_missing` | Backup rows and archive members do not agree; create a complete export. |
| `dr_volume_member_mismatch`, `dr_volume_member_missing`, `dr_volume_archive_invalid` | Volume archive/member inventory is incomplete or unsafe; do not bypass validation. |
| `dr_target_config_exists`, `dr_target_volume_exists` | Destination conflict; review and explicitly choose a force option where supported. |
| `dr_master_key_missing`, `dr_master_key_invalid`, `dr_local_passphrase_required` | Portable identity is unavailable/invalid or local wrapping credentials are missing. |
| `disk_full` | Export output filesystem lacks the conservative free-space budget. |
| `dr_import_commit_failed` | Commit failed; external installs are rolled back where possible. Inspect reported paths and retry on a clean target. |

Additional machine-readable refusals (including the specific failure points above):

| Code | Operator action |
|---|---|
| `disk_full` | Free-space budget failed; free output-filesystem capacity or select a suitable volume. |
| `dr_audit_write_failed` | Audit/backup record failed; inspect durable records and preserve the bundle/staging evidence before retrying. |
| `dr_backup_list_failed` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_export_required` | Durable backup rows exist; re-run export with `--include-backups` to avoid dangling backup references. |
| `dr_backup_member_invalid` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_member_mismatch` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_member_missing` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_scan_truncated` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_set_record_failed` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_backup_stage_failed` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_bundle_invalid` | Bundle format/authentication is invalid or unsupported; preserve the artifact and use a compatible trusted exporter. |
| `dr_bundle_write_failed` | Bundle format/authentication is invalid or unsupported; preserve the artifact and use a compatible trusted exporter. |
| `dr_config_invalid` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_config_missing` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_config_stage_failed` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_config_too_large` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_database_unavailable` | State database is unavailable, absent or invalid; verify SQLite integrity and the authenticated state.db member. |
| `dr_epoch_invalid` | Data epoch could not be validated; treat the bundle as suspect and check the authenticated DB/manifest pair. |
| `dr_epoch_mismatch` | Data epoch could not be validated; treat the bundle as suspect and check the authenticated DB/manifest pair. |
| `dr_epoch_read_failed` | Data epoch could not be validated; treat the bundle as suspect and check the authenticated DB/manifest pair. |
| `dr_host_live` | Quiescence/live-state guard failed; stop the daemon, settle jobs, and retry or explicitly accept live-export risk. |
| `dr_import_commit_failed` | Staging or commit failed; inspect the specific filesystem error and rollback paths, then retry on a clean target. |
| `dr_inventory_failed` | Inventory query or manifest comparison failed; investigate the restored/source DB and quarantine inconsistent bundles. |
| `dr_inventory_mismatch` | Inventory query or manifest comparison failed; investigate the restored/source DB and quarantine inconsistent bundles. |
| `dr_inventory_read_failed` | Inventory query or manifest comparison failed; investigate the restored/source DB and quarantine inconsistent bundles. |
| `dr_job_scan_failed` | Quiescence/live-state guard failed; stop the daemon, settle jobs, and retry or explicitly accept live-export risk. |
| `dr_job_scan_truncated` | Quiescence/live-state guard failed; stop the daemon, settle jobs, and retry or explicitly accept live-export risk. |
| `dr_live_probe_failed` | Quiescence/live-state guard failed; stop the daemon, settle jobs, and retry or explicitly accept live-export risk. |
| `dr_local_passphrase_required` | Supply the required hidden-prompt or environment passphrase; verify it belongs to the source/target role named in the error. |
| `dr_manifest_digest_failed` | Read the detailed diagnostic, correct the failed precondition, and retry without bypassing the safety check. |
| `dr_manifest_invalid` | Read the detailed diagnostic, correct the failed precondition, and retry without bypassing the safety check. |
| `dr_manifest_serialize_failed` | Read the detailed diagnostic, correct the failed precondition, and retry without bypassing the safety check. |
| `dr_master_key_invalid` | Portable/local master-key handling failed; verify source key availability, local passphrase, destination path and file permissions. |
| `dr_master_key_missing` | Portable/local master-key handling failed; verify source key availability, local passphrase, destination path and file permissions. |
| `dr_master_key_passphrase_required` | Supply the required hidden-prompt or environment passphrase; verify it belongs to the source/target role named in the error. |
| `dr_master_key_stage_failed` | Portable/local master-key handling failed; verify source key availability, local passphrase, destination path and file permissions. |
| `dr_master_key_unwrap_failed` | Portable/local master-key handling failed; verify source key availability, local passphrase, destination path and file permissions. |
| `dr_master_key_wrap_failed` | Portable/local master-key handling failed; verify source key availability, local passphrase, destination path and file permissions. |
| `dr_output_exists` | Output path exists or cannot be inspected safely; choose a new regular-file destination and check directory permissions. |
| `dr_output_unavailable` | Output path exists or cannot be inspected safely; choose a new regular-file destination and check directory permissions. |
| `dr_passphrase_required` | Supply the required hidden-prompt or environment passphrase; verify it belongs to the source/target role named in the error. |
| `dr_restore_audit_failed` | Audit/backup record failed; inspect durable records and preserve the bundle/staging evidence before retrying. |
| `dr_schema_mismatch` | Schema metadata is unknown, incompatible or unreadable; use a compatible binary and never downgrade a database. |
| `dr_schema_read_failed` | Schema metadata is unknown, incompatible or unreadable; use a compatible binary and never downgrade a database. |
| `dr_schema_unknown` | Schema metadata is unknown, incompatible or unreadable; use a compatible binary and never downgrade a database. |
| `dr_snapshot_failed` | Database snapshot operation failed; repair SQLite health/permissions and retry from a quiescent host. |
| `dr_staging_failed` | Staging or commit failed; inspect the specific filesystem error and rollback paths, then retry on a clean target. |
| `dr_state_database_invalid` | State database is unavailable, absent or invalid; verify SQLite integrity and the authenticated state.db member. |
| `dr_state_extract_failed` | Staging or commit failed; inspect the specific filesystem error and rollback paths, then retry on a clean target. |
| `dr_state_missing` | State database is unavailable, absent or invalid; verify SQLite integrity and the authenticated state.db member. |
| `dr_tampered` | Integrity/authentication failed; do not import or modify the bundle. |
| `dr_target_backup_exists` | Backup inventory/member/sink operation failed; repair the sink or make the export include every referenced backup row. |
| `dr_target_config_exists` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_target_config_invalid` | Configuration source or target is missing, oversized, unsafe or unavailable; correct the regular-file path and explicit force policy. |
| `dr_target_key_exists` | Target is not fresh or a destination conflicts/is unsafe; use a fresh target and inspect paths without following symlinks. |
| `dr_target_not_fresh` | Target is not fresh or a destination conflicts/is unsafe; use a fresh target and inspect paths without following symlinks. |
| `dr_target_unavailable` | Target is not fresh or a destination conflicts/is unsafe; use a fresh target and inspect paths without following symlinks. |
| `dr_target_volume_exists` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_target_volume_invalid` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_unknown_schema` | Schema metadata is unknown, incompatible or unreadable; use a compatible binary and never downgrade a database. |
| `dr_volume_archive_invalid` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_config_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_config_update_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_export_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_extract_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_limit_invalid` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_member_mismatch` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_member_missing` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_stage_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_target_invalid` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_volume_validate_failed` | Volume path, inventory, size, staging or extraction validation failed; fix mount paths/symlinks/special files or size cap. |
| `dr_wrong_passphrase` | Supply the required hidden-prompt or environment passphrase; verify it belongs to the source/target role named in the error. |
| `schema_too_new` | Schema metadata is unknown, incompatible or unreadable; use a compatible binary and never downgrade a database. |

The CLI also emits more specific `dr_*` codes for I/O, staging, audit, schema,
key wrapping and volume errors. The source verifier checks that every literal
`dr_*`/`schema_too_new`/`disk_full` code used by `commands_dr.rs` appears in
this runbook, so the operator matrix cannot silently drift.

## Two-host drill

`scripts/dr-drill.sh` coordinates source export, off-host transfer, local bundle
inspection, a manual source-destruction confirmation, target import dry-run and
import, basic doctor, systemd start, and an externally reachable app health
check. It deliberately does not provision or destroy cloud resources: the
operator must use the provider's authenticated control plane to create and
destroy disposable VMs. Supply `DR_SOURCE_HOST`, `DR_TARGET_HOST`, and
`DR_HEALTH_URL`; run only with disposable source and fresh target hosts. The
script requires typing `DESTROYED` after the source VM has actually been
destroyed. Its success is evidence for that run only, not a permanent DR SLO.
