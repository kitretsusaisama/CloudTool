# P21.03 — Persistence port inventory

**Source-derived inventory; not an adapter parity claim.**

The current source declares **172 `StoragePort` async methods** and **29 `JobPort` async methods**. These counts are derived directly from the trait declarations in `crates/sovereign-core/src/ports/storage.rs` and `crates/sovereign-core/src/ports/jobs.rs`. The table records method names and a conservative review category. Categories are triage hints, not proof of SQL shape, transaction boundaries, idempotency, determinism, or file-system dependency.

## Acceptance rule

Every method must be traced to all implementations and call sites, then receive an explicit disposition: (a) one linearizable read; (b) one Raft-atomic mutation; (c) a bounded atomic batch with an idempotency receipt; (d) a redesigned multi-step saga; or (e) retained outside the HA store. No method is considered migrated because its name appears below. The SQLite adapter remains authoritative until method-level tests demonstrate behavioral parity.

## StoragePort (172 methods)

| Section | Method | Initial review category |
|---|---|---|
| Meta | `schema_version` | Read/query; linearizable where authoritative |
| Meta | `core_tables` | Read/query; linearizable where authoritative |
| App | `get_app` | Read/query; linearizable where authoritative |
| App | `get_app_runtime_config` | Read/query; linearizable where authoritative |
| App | `set_app_runtime_config` | Mutation; transactional semantics review |
| App | `get_app_by_name` | Read/query; linearizable where authoritative |
| App | `list_apps` | Read/query; linearizable where authoritative |
| App | `create_app` | Mutation; transactional semantics review |
| App | `update_app` | Mutation; transactional semantics review |
| App | `archive_app` | Mutation; transactional semantics review |
| Deployment | `begin_deployment` | Mutation; transactional semantics review |
| Deployment | `transition_deployment` | Atomic state-machine / CAS / idempotency review |
| Deployment | `get_deployment` | Read/query; linearizable where authoritative |
| Deployment | `list_deployments` | Read/query; linearizable where authoritative |
| Deployment | `get_current_deployment` | Read/query; linearizable where authoritative |
| Deployment | `list_healthy_deployments_before` | Read/query; linearizable where authoritative |
| Deployment | `list_healthy_deployments_before_id` | Read/query; linearizable where authoritative |
| Deployment | `set_rollback_target` | Atomic state-machine / CAS / idempotency review |
| Deployment | `set_deployment_host_port` | Mutation; transactional semantics review |
| Deployment | `set_deployment_job_id` | Mutation; transactional semantics review |
| Deployment | `get_deployment_by_job_id` | Read/query; linearizable where authoritative |
| Deployment | `set_deployment_failure` | Mutation; transactional semantics review |
| Remote Deployment Saga (P11.13–P11.20) | `create_remote_deployment_saga` | Mutation; transactional semantics review |
| Remote Deployment Saga (P11.13–P11.20) | `advance_remote_deployment_saga` | Atomic state-machine / CAS / idempotency review |
| Remote Deployment Saga (P11.13–P11.20) | `get_remote_deployment_saga` | Read/query; linearizable where authoritative |
| Remote Deployment Saga (P11.13–P11.20) | `list_remote_deployment_saga_events` | Read/query; linearizable where authoritative |
| Remote Deployment Saga (P11.13–P11.20) | `list_recoverable_remote_deployment_sagas` | Read/query; linearizable where authoritative |
| Remote Deployment Saga (P11.13–P11.20) | `record_remote_deployment_step_receipt` | Atomic state-machine / CAS / idempotency review |
| Remote Deployment Saga (P11.13–P11.20) | `get_remote_deployment_step_receipt` | Read/query; linearizable where authoritative |
| Deploy Lease | `acquire_deploy_lease` | Atomic state-machine / CAS / idempotency review |
| Deploy Lease | `release_deploy_lease` | Atomic state-machine / CAS / idempotency review |
| Deploy Lease | `list_deploy_leases` | Read/query; linearizable where authoritative |
| Deploy Lease | `list_incomplete_deployments` | Read/query; linearizable where authoritative |
| Domain | `add_domain` | Mutation; transactional semantics review |
| Domain | `remove_domain` | Mutation; transactional semantics review |
| Domain | `list_domains` | Read/query; linearizable where authoritative |
| Domain | `route_inventory` | Mutation; transactional semantics review |
| Domain | `get_domain_by_hostname` | Read/query; linearizable where authoritative |
| Domain | `verify_domain` | Mutation; transactional semantics review |
| Domain | `update_domain_policy` | Mutation; transactional semantics review |
| Domain | `add_preview_domain_from_wildcard` | Mutation; transactional semantics review |
| Secrets | `put_secret` | Mutation; transactional semantics review |
| Secrets | `get_secret` | Read/query; linearizable where authoritative |
| Secrets | `list_secrets` | Read/query; linearizable where authoritative |
| Secrets | `delete_secret` | Mutation; transactional semantics review |
| Secrets | `rotate_secret` | Mutation; transactional semantics review |
| Secrets | `set_secret_status` | Mutation; transactional semantics review |
| Servers | `add_server` | Mutation; transactional semantics review |
| Servers | `get_server` | Read/query; linearizable where authoritative |
| Servers | `list_servers` | Read/query; linearizable where authoritative |
| Servers | `set_server_status` | Mutation; transactional semantics review |
| Servers | `touch_server` | Mutation; transactional semantics review |
| Servers | `remove_server` | Mutation; transactional semantics review |
| Servers | `set_server_hosting_mode` | Mutation; transactional semantics review |
| Backups | `begin_backup` | Local-file / operational boundary review |
| Backups | `complete_backup` | Local-file / operational boundary review |
| Backups | `verify_backup` | Local-file / operational boundary review |
| Backups | `get_backup` | Local-file / operational boundary review |
| Backups | `list_backups` | Local-file / operational boundary review |
| Backups | `delete_backup` | Local-file / operational boundary review |
| Backups | `prune_backups` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `create_backup_set` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `get_backup_set` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `list_backup_sets` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `list_backup_artifacts` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `update_backup_set_state` | Local-file / operational boundary review |
| Backup Sets (Phase 10.1) | `delete_backup_set` | Local-file / operational boundary review |
| Data Epoch Guard (Phase 10.2) | `get_data_epoch` | Read/query; linearizable where authoritative |
| Data Epoch Guard (Phase 10.2) | `increment_data_epoch` | Mutation; transactional semantics review |
| Data Epoch Guard (Phase 10.2) | `prune_operational` | Mutation; transactional semantics review |
| Users | `create_user` | Mutation; transactional semantics review |
| Users | `get_user` | Read/query; linearizable where authoritative |
| Users | `get_user_by_email` | Read/query; linearizable where authoritative |
| Users | `list_users` | Read/query; linearizable where authoritative |
| Users | `set_user_role` | Mutation; transactional semantics review |
| Users | `touch_user` | Mutation; transactional semantics review |
| Users | `set_user_password_hash` | Mutation; transactional semantics review |
| Users | `get_user_password_hash` | Read/query; linearizable where authoritative |
| Users | `set_user_display_name` | Mutation; transactional semantics review |
| Users | `disable_user` | Mutation; transactional semantics review |
| Users | `enable_user` | Mutation; transactional semantics review |
| Users | `get_user_disabled_at` | Read/query; linearizable where authoritative |
| Login Throttle (B8) | `login_throttle_state` | Mutation; transactional semantics review |
| Login Throttle (B8) | `record_login_failure` | Mutation; transactional semantics review |
| Login Throttle (B8) | `clear_login_failures` | Mutation; transactional semantics review |
| Oidc Identity Links (S3.7) | `get_user_by_oidc_subject` | Read/query; linearizable where authoritative |
| Oidc Identity Links (S3.7) | `get_user_oidc_subject` | Read/query; linearizable where authoritative |
| Oidc Identity Links (S3.7) | `set_user_oidc_subject` | Mutation; transactional semantics review |
| Api Tokens | `create_api_token` | Mutation; transactional semantics review |
| Api Tokens | `list_api_tokens` | Read/query; linearizable where authoritative |
| Api Tokens | `list_all_api_tokens` | Read/query; linearizable where authoritative |
| Api Tokens | `get_api_token` | Read/query; linearizable where authoritative |
| Api Tokens | `delete_api_token` | Mutation; transactional semantics review |
| Api Tokens | `prune_expired_api_tokens` | Atomic state-machine / CAS / idempotency review |
| Bootstrap State | `get_bootstrap_admin` | Read/query; linearizable where authoritative |
| Bootstrap State | `set_bootstrap_admin` | Mutation; transactional semantics review |
| Audit | `append_audit` | Mutation; transactional semantics review |
| Audit | `query_audit` | Mutation; transactional semantics review |
| Audit | `query_audit_page` | Mutation; transactional semantics review |
| Audit | `count_audit` | Read/query; linearizable where authoritative |
| Backup | `vacuum_into` | Mutation; transactional semantics review |
| Backup | `record_update` | Mutation; transactional semantics review |
| Backup | `last_update` | Mutation; transactional semantics review |
| Backup | `list_updates` | Read/query; linearizable where authoritative |
| Backup | `mark_update_rolled_back` | Atomic state-machine / CAS / idempotency review |
| Notifier Channels (Stream B) | `create_notifier_channel` | Mutation; transactional semantics review |
| Notifier Channels (Stream B) | `list_notifier_channels` | Read/query; linearizable where authoritative |
| Notifier Channels (Stream B) | `disable_notifier_channel` | Mutation; transactional semantics review |
| Notifier Channels (Stream B) | `log_notifier_delivery` | Mutation; transactional semantics review |
| V1.0 Server Heartbeat (Multi | `update_server_heartbeat` | Mutation; transactional semantics review |
| V1.0 Server Heartbeat (Multi | `update_server_heartbeat_protocol` | Mutation; transactional semantics review |
| V1.0 Ssh Key Registry (Multi | `add_ssh_key` | Mutation; transactional semantics review |
| V1.0 Ssh Key Registry (Multi | `get_ssh_key_by_fingerprint` | Read/query; linearizable where authoritative |
| V1.0 Ssh Key Registry (Multi | `get_ssh_key_by_label` | Read/query; linearizable where authoritative |
| V1.0 Ssh Key Registry (Multi | `touch_ssh_key` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `create_credential` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `get_credential_by_hash` | Read/query; linearizable where authoritative |
| V1.5 Fleet Credentials (Phase 11.1) | `consume_enroll_credential` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `exchange_enroll_credential` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `revoke_credentials` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `claim_agent_instance` | Atomic state-machine / CAS / idempotency review |
| V1.5 Fleet Credentials (Phase 11.1) | `renew_agent_instance` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `verify_agent_instance` | Mutation; transactional semantics review |
| V1.5 Fleet Credentials (Phase 11.1) | `release_agent_instance` | Atomic state-machine / CAS / idempotency review |
| V1.5 Fleet Credentials (Phase 11.1) | `touch_credential` | Mutation; transactional semantics review |
| V1.0 App Metrics (Auto | `append_app_metric` | Mutation; transactional semantics review |
| V1.0 App Metrics (Auto | `list_app_metrics` | Read/query; linearizable where authoritative |
| Git Source (Auto | `get_git_source` | Read/query; linearizable where authoritative |
| Git Source (Auto | `upsert_git_source` | Mutation; transactional semantics review |
| Git Source (Auto | `delete_git_source` | Mutation; transactional semantics review |
| Git Source (Auto | `list_pollable_sources` | Read/query; linearizable where authoritative |
| Git Source (Auto | `record_observed_commit` | Mutation; transactional semantics review |
| Git Source (Auto | `record_deployed_commit` | Mutation; transactional semantics review |
| Webhook Event Inbox | `insert_event` | Mutation; transactional semantics review |
| Webhook Event Inbox | `attach_job` | Mutation; transactional semantics review |
| Webhook Event Inbox | `count_inbox_since` | Read/query; linearizable where authoritative |
| Webhook Event Inbox | `list_recent_events` | Read/query; linearizable where authoritative |
| Webhook Event Inbox | `prune_inbox_before` | Atomic state-machine / CAS / idempotency review |
| Build Record (Phase 04) | `insert_build_record` | Mutation; transactional semantics review |
| Build Record (Phase 04) | `get_build_record` | Read/query; linearizable where authoritative |
| Build Record (Phase 04) | `list_build_records` | Read/query; linearizable where authoritative |
| Build Record (Phase 04) | `update_build_record_state` | Mutation; transactional semantics review |
| Event Outbox | `enqueue_outbox` | Atomic state-machine / CAS / idempotency review |
| Event Outbox | `claim_outbox_batch` | Atomic state-machine / CAS / idempotency review |
| Event Outbox | `settle_outbox` | Atomic state-machine / CAS / idempotency review |
| Event Outbox | `count_pending_outbox` | Read/query; linearizable where authoritative |
| Event Outbox | `count_dead_outbox` | Read/query; linearizable where authoritative |
| Event Outbox | `prune_delivered_outbox` | Atomic state-machine / CAS / idempotency review |
| Event Outbox | `list_outbox_subscriptions` | Read/query; linearizable where authoritative |
| Event Outbox | `add_outbox_subscription` | Atomic state-machine / CAS / idempotency review |
| Event Outbox | `remove_outbox_subscription` | Atomic state-machine / CAS / idempotency review |
| Phase 12.1 Cloud Credentials | `upsert_cloud_credential` | Mutation; transactional semantics review |
| Phase 12.1 Cloud Credentials | `upsert_cloud_credential_audited` | Mutation; transactional semantics review |
| Phase 12.1 Cloud Credentials | `get_cloud_credential` | Read/query; linearizable where authoritative |
| Phase 12.1 Cloud Credentials | `list_cloud_credentials` | Read/query; linearizable where authoritative |
| Phase 12.1 Cloud Credentials | `delete_cloud_credential` | Mutation; transactional semantics review |
| Phase 12.1 Cloud Credentials | `delete_cloud_credential_audited` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `get_preview_policy` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `set_preview_policy` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `create_preview` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `get_preview` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `get_preview_by_hostname` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `find_open_preview` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `list_previews` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `list_expired_previews` | Read/query; linearizable where authoritative |
| Phase 15 Preview Environments | `update_preview_status` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `set_preview_failure` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `update_preview_revision` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `update_preview_commit` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `set_preview_build` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `mark_preview_live` | Mutation; transactional semantics review |
| Phase 15 Preview Environments | `list_apps_by_kind` | Read/query; linearizable where authoritative |

## JobPort (29 methods)

| Method | Initial review category |
|---|---|
| `submit_job` | Mutation; transactional semantics review |
| `get_job` | Read/query; linearizable where authoritative |
| `list_jobs` | Read/query; linearizable where authoritative |
| `metrics_for_kind` | Read/query; linearizable where authoritative |
| `claim_job` | Atomic state-machine / CAS / idempotency review |
| `claim_inspection` | Atomic state-machine / CAS / idempotency review |
| `save_checkpoint` | Atomic state-machine / CAS / idempotency review |
| `advance` | Atomic state-machine / CAS / idempotency review |
| `renew_lease` | Atomic state-machine / CAS / idempotency review |
| `settle_job` | Atomic state-machine / CAS / idempotency review |
| `request_cancel` | Mutation; transactional semantics review |
| `operator_transition` | Atomic state-machine / CAS / idempotency review |
| `reclaim_expired_leases` | Atomic state-machine / CAS / idempotency review |
| `expire_deadlines` | Atomic state-machine / CAS / idempotency review |
| `rearm_retryables` | Atomic state-machine / CAS / idempotency review |
| `ensure_schedule` | Mutation; transactional semantics review |
| `list_schedules` | Read/query; linearizable where authoritative |
| `due_schedules` | Read/query; linearizable where authoritative |
| `advance_schedule` | Atomic state-machine / CAS / idempotency review |
| `set_schedule_enabled` | Mutation; transactional semantics review |
| `enqueue_command` | Mutation; transactional semantics review |
| `pending_commands` | Read/query; linearizable where authoritative |
| `claim_agent_commands` | Atomic state-machine / CAS / idempotency review |
| `mark_dispatched` | Atomic state-machine / CAS / idempotency review |
| `record_ack` | Atomic state-machine / CAS / idempotency review |
| `record_ack_for_instance` | Atomic state-machine / CAS / idempotency review |
| `get_command` | Read/query; linearizable where authoritative |
| `has_dispatched_commands` | Read/query; linearizable where authoritative |
| `expire_commands` | Atomic state-machine / CAS / idempotency review |

## Known compatibility hazards

- The SQLite adapter uses SQLx pool transactions and local connection state. rqlite transaction boundaries must be expressed as one `/db/execute?transaction` request; explicit SQL transaction statements are prohibited.
- SQLite triggers, `RETURNING`, foreign-key enforcement, insert/update row counts, and `ON CONFLICT` behavior must be qualified against the pinned rqlite engine on the full migration set.
- Job claims, leases, checkpoints, scheduler state, command delivery, outbox/inbox, receipts and remote-deployment step receipts must preserve the current FSM, monotonic fences and idempotency under concurrent daemons.
- File operations (e.g., backup artifacts, compaction, integrity checks, bundle encryption) cannot operate on rqlite-managed files. Use supported rqlite backup/load APIs or retain a local/off-cluster artifact boundary.
- Multi-step remote deployment, domain mutation and cloud credential operations must remain explicit sagas with durable intent, idempotency and reconciliation. A single SQL batch cannot make external side effects atomic.
- SQLite uses generated IDs and timestamps at different call sites. HA SQL must receive deterministic values from the application and cannot rely on node-local random/time functions.

## Current P21.03 implementation boundary

`RqliteOperationStore` currently provides the v2 receipt table (request ID + operation + deterministic payload SHA-256) and an operation-level `apply_once`/`reconcile_apply_once` primitive; `RqliteFencingStore` provides the fencing-token table and claim/renew/release primitives. `ParameterizedStatement` and `RqliteTransport` provide bounded, parameterized, linearizable reads and no-blind-retry transactional writes. These building blocks are **not** a `StoragePort` or `JobPort` implementation. No use case or daemon composition root is switched to rqlite in this increment.

## Next proof required

Create an implementation mapping file with one row per method, SQL request, expected row count, failure semantics, idempotency key, fencing inputs, and a test ID. That mapping plus behavioral tests must pass before the first method is routed to rqlite.
