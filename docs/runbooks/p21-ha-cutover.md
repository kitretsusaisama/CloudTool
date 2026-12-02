# P21 HA cutover and recovery runbook

**Status: engineering runbook; not an authorization to cut over production.**
P21 G6, P20 G5, and P11 G3 must be signed off first. Keep the SQLite adapter
as the only authoritative production store until the full method matrix and
live qualification evidence are accepted.

## Preflight

- Confirm three independent failure domains, stable DNS and advertised API/Raft
  addresses, synchronized UTC clocks, private disks, firewall policy and PKI.
- Confirm rqlite version `10.7.4` and independently verify installer checksum.
- Confirm the ACL file is identical in policy (but uses unique credentials per
  environment), `status`, `join`, `membership`, `data`, `backup`, and `load`
  identities have only their documented permissions, and all HTTP/Raft paths
  require mTLS.
- Capture `sovereign ha status`, source SQLite migration version, `data_epoch`,
  audit high-water mark, critical aggregate counts/checksums and a known-good
  encrypted `.sovdr` backup.
- Close P20 G5 and P11 G3 with signed evidence. A failed upstream gate blocks
  cutover regardless of the HA test result.

## Initial bootstrap

1. Generate a reviewed three-node inventory with unique node IDs, API/Raft
   advertised addresses and distinct failure domains.
2. Run `sovereign ha provision-initial` once per host. Copy the PKI and ACL
   files using the approved secret-delivery process.
3. Start the initial nodes with `rqlite@.service` on three hosts. Do not start
   any subset with a reduced bootstrap expectation.
4. Verify exactly three voters, all reachable, exactly one leader, and
   successful status/ready checks using mTLS plus the dedicated ACL account.
5. Record the topology snapshot, engine version, node identities, time and
   host/failure-domain mapping in the qualification evidence package.

## Replace a voter

Use the non-voter-first procedure. The new host must not increase Raft quorum
requirements until it has joined and been checked independently.

1. Confirm the current three-voter cluster is healthy and no maintenance or
   failure is active.
2. Provision the replacement with `sovereign ha provision-replacement`,
   supplying the current three Raft addresses and three distinct existing
   failure-domain labels. The service environment selects
   `rqlite-read-replica@.service` and the `join-read-only` ACL principal.
3. Journal `join-read-replica-intent`, then start the read-replica service on
   the new host. The node joins as a non-voter and the existing three-voter
   quorum is unchanged.
4. Run `verify-read-replica-join` to verify visible, reachable, non-voting
   membership. This alone does not prove the replica has caught up.
5. Promote using `promote-read-replica --replica-https-origin https://...:4001`.
   The command verifies that the endpoint matches the candidate's advertised
   host:port and blocks on rqlite `/readyz?sync&timeout=4s`, requiring node,
   leader, store and sync readiness before changing voter membership. Perform
   the application's own health checks as a separate release gate. Verify four
   reachable voters and one leader before demoting anyone.
6. Demote a reachable non-leader old voter, referencing the verified promotion
   operation ID. Verify three reachable voters and a leader after demotion.
7. Stop/drain the old daemon at the host, settle local side effects, record a
   drain attestation, and remove the demoted non-voting node from membership.
8. Preserve its old data directory sealed and offline. Never rejoin it as a
   voter without a separately reviewed restore/re-enrollment procedure.

On interruption, run `sovereign ha pending-operations`. Use
`sovereign ha reconcile-operation --operation-id ...` only to read current
membership and append a verified result. It never retries the API mutation.
If current topology does not prove the expected postcondition, leave the
operation pending and escalate. Never delete or edit journal files to make the
workflow appear complete.

## Data migration

1. Freeze every writer: daemon instances, job schedulers, deployers, webhook
   ingestion, external automation and maintenance jobs. Record who attested
   the freeze and how it was verified. The attestation is still required for
   any direct SQLx pools, callers using `from_pool`, external services or
   third-party processes that do not take the Sovereign migration lease.
2. Stop all daemon/worker processes that own file-backed `SqliteState` handles.
   `prepare-migration` obtains a nonblocking exclusive kernel lock and refuses
   to proceed while any guarded Sovereign state remains open. It publishes a
   durable freeze marker before releasing the lock. A later daemon restart will
   refuse to open the source SQLite database while that marker is present.
3. Run `sovereign ha prepare-migration` against the standalone SQLite source.
   Store `snapshot.sqlite` and `manifest.json` on encrypted private storage.
3. Verify source row counts, schema digest, migration version, foreign keys,
   application/user version, `data_epoch`, audit high-water marks and business
   aggregates independently. The implementation currently compares schema,
   row counts and epoch; audit high-water/business aggregate comparison remains
   an explicit additional cutover gate.
4. Start an isolated single-voter rqlite node with no route to production
   writers. Run `sovereign ha boot-migration`. Check the returned journal.
5. Verify the imported data independently. Only then add the two other voters
   using the initial-cluster procedure and wait for full catch-up.
6. Keep the source freeze marker in place after successful cutover. Never thaw
   the old SQLite source as a convenience fallback. To inspect a freeze use
   `sovereign ha inspect-migration-freeze --source-db /path/to/sovereign.db`.
   Only after a documented rollback has restored the SQLite database as the
   single intended authority may an operator run
   `sovereign ha thaw-migration --source-db /path/to/sovereign.db --freeze-id <uuid> --actor <operator> --reason <rollback-reason> --confirm "THAW SQLITE WRITERS"`.
   The command writes and fsyncs the thaw audit record before it removes the
   marker. A failure or interrupted migration intentionally leaves the source
   frozen; inspect the marker and reconcile the cutover before thawing.
7. Keep external ingress and writers disabled until the full storage adapter,
   agent fencing and T23 qualification are accepted. Do not dual-write SQLite
   and rqlite. Do not let the old SQLite primary rejoin as a writer.

## Backup and disaster recovery

- Run `sovereign ha backup-create` with an off-cluster destination, unique
  passphrase from a secret manager and independent object-store retention.
- Keep at least one immutable copy in a separate security/failure domain. The
  three voters do not count as backup copies.
- Verify the `.sovdr` bundle by restoring it to a fresh, isolated, one-node
  cluster using `sovereign ha backup-restore` and the separate `load` identity.
- Record restore point, `data_epoch`, migration version, integrity and elapsed
  time. Join other voters only after restore verification.
- A restored cluster is not safe to accept production writes merely because
  `/boot` succeeded. Re-enroll it into the control plane, increment/verify
  epoch policy, fence stale writers and prove only one authority is active.

## Rollback

Rollback is a controlled outage: stop all writers, fence old and new daemons,
record the last committed epoch and audit/job high-water marks, choose one
verified authority, restore/cut back under a change record, and verify business
invariants before enabling traffic. Never use automatic local SQLite fallback,
never run both stores writable, and never retry an uncertain external effect
without reconciling its durable receipt at the target.
