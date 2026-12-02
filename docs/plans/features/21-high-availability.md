# 21 — Three-node rqlite high-availability control plane

**Feature:** V2 control-plane availability (three voting nodes, one-voter
failure tolerance).
**Test family:** T23.
**Gate:** G6.
**Depends on:** P11 fleet identity/fencing and agent protocol; P18 DR
export/import and epoch discipline; P19 crash/recovery/error contracts; P20
performance and SQLite footprint. P20 G5 and P11 multi-host G3 remain open in
the supplied baseline and therefore block production activation even when this
phase's source is present.

**Scope source:** `Research-3.md` §11.4 explicitly calls for a
"rqlite-based HA control plane (3-server, tolerates 1 failure)" in V2.
This document turns that roadmap item into an implementation contract. P21.01
through P21.07 now have source increments, but several remain partial because
method-level persistence parity, target-side fencing enforcement, live cluster
execution and G6 evidence are not complete. P21 is not enabled as the authoritative
production database.

---

## 1. Current state and constraints

The existing control-plane persistence adapter is `sovereign-storage-sqlite`.
`SqliteState` opens a local file through SQLx; use cases consume the broad
`StoragePort`; daemon and CLI composition roots construct the SQLite adapter.
The adapter uses local connection transactions, migration execution, SQLite
triggers, `VACUUM INTO`, WAL and file-level integrity checks.

rqlite is a separate distributed database process with a SQLite storage engine
and a Raft replicated log. It is **not** a drop-in replacement for the SQLx
pool:

1. Writes must use rqlite's HTTP API. Direct modification of its on-disk
   `db.sqlite` is unsupported and can corrupt the replicated state.
2. Explicit SQL `BEGIN`, `COMMIT`, and `ROLLBACK` are documented as unsupported
   because failure during an explicit transaction may leave the system in a
   hard-to-use state. Multi-statement API requests provide a narrower atomic
   batch primitive, but this must be proven against Sovereign's call sites.
3. Writes are serialized through the Raft leader. rqlite provides HA and
   fault tolerance, not write scaling. Write latency depends on disk and
   inter-node network latency.
4. A three-voter cluster requires two voters for quorum. Losing two voters
   intentionally stops writes. A two-node cluster is not an acceptable
   production substitute.
5. rqlite's default weak reads are not authoritative. State-machine decisions,
   lease claims, fencing checks and recovery decisions use `level=strong`.
   The API documentation warns that `level=linearizable` is not robust when
   read replicas are present; P21.02 intentionally introduces a temporary
   read replica during safe replacement, so the adapter does not use that mode
   for authoritative decisions.

Primary reference material:

- [rqlite v10.7.4 release](https://github.com/rqlite/rqlite/releases/tag/v10.7.4)
- [Automatic clustering](https://rqlite.io/docs/clustering/automatic-clustering/)
- [Security and ACL permissions](https://rqlite.io/docs/guides/security/)
- [Cluster client discovery](https://rqlite.io/docs/clustering/cluster-client/)
- [Read consistency](https://rqlite.io/docs/api/read-consistency/)
- [Backup and restore](https://rqlite.io/docs/guides/backup/)
- [rqlite FAQ: transactions and direct access](https://rqlite.io/docs/faq/)

The release baseline is pinned to rqlite **v10.7.4** as of 2026-11-24. The
installer's architecture-specific SHA-256 constants are checked before
extraction. This release fixes time-function rewriting across nodes configured
in different timezones. P21.03 must still generate authoritative IDs and
timestamps at the application boundary and standardize all cluster hosts to
UTC. Updating this pin requires a release review, checksum refresh,
compatibility run and a committed change record.

---

## 2. P21 architecture

### 2.1 Target topology

- Exactly three voting nodes for the initial production profile.
- One node per independent host / failure domain; never three containers on one
  host represented as HA.
- Stable, unique node IDs and explicit advertised API and Raft addresses.
- Low-latency, predictable, private inter-node network. Raft port 4002 is
  reachable only by cluster peers. HTTPS API port 4001 is restricted to
  approved control-plane clients and cluster peers.
- HTTPS client authentication for API access and mutual TLS for node-to-node
  Raft traffic. ACL authentication remains enabled even with mTLS.
- Dedicated non-root service user; data and private-key directories are
  private; no public unauthenticated status/ready access.
- Three-node `bootstrap-expect=3`; do not silently bootstrap a two-node or
  single-node cluster and label it production HA.
- No automatic removal of voting nodes on a short reachability timeout.

### 2.2 Component boundaries

```text
Sovereign CLI / Daemon
        |
        | HTTPS + mTLS + scoped ACL
        v
Sovereign HA client (seed discovery, topology, quorum and leader state)
        |
        +---- rqlite API node 1 ----+
        +---- rqlite API node 2 ----+---- Raft replicated log / SQLite FSM
        +---- rqlite API node 3 ----+

Sovereign StoragePort use cases
        |
        +---- SQLite adapter (single-node mode; unchanged)
        |
        +---- rqlite adapter (later P21 slice; not enabled in P21.01)
```

The `sovereign-ha` crate is deliberately independent of `sovereign-core` and
`sovereign-storage-sqlite`. It must not gain a dependency on the private
rqlite data directory, nor expose an arbitrary raw SQL method to the CLI.

### 2.3 Health classification

For the three-voter profile:

| Condition | Report | CLI exit |
|---|---|---:|
| Exactly 3 voting members, 3 reachable, exactly 1 reachable leader | `healthy` | 0 |
| Exactly 3 voting members, 2 reachable, exactly 1 reachable leader | `degraded` | 3 |
| Fewer than 2 reachable voters, no reachable leader, incorrect membership, or ambiguous leader | `unavailable` | 6 / refusal |

Read replicas do not count toward the voting quorum. An unreachable reported
leader is not treated as a healthy elected leader while a new election may be
underway. A missing member is not silently reinterpreted as a smaller healthy
cluster.

---

## 3. Implementation phases

### Current delivery status (2026-11-24)

| Phase | Source status | Production status | Blocking evidence |
|---|---|---|---|
| P21.01 topology | Implemented | Not qualified | Compile, TLS/ACL and three-host bootstrap |
| P21.02 lifecycle/provisioning | Implemented source workflows | Not qualified | systemd/rqlite flag verification, real join/replace/crash recovery |
| P21.03 storage boundary | Operation-level primitives only | Incomplete | 201 port methods not mapped/ported; daemon remains SQLite |
| P21.04 migration | Offline snapshot and isolated `/boot` source path | Not qualified | Real rqlite import, full schema/trigger/FK parity, cutback exercise |
| P21.05 fencing | Cluster token primitives | Incomplete | Target-side durable rejection and daemon/agent integration absent |
| P21.06 backup/DR | rqlite API backup + encrypted bundle source path | Not qualified | Live backup, stream trailer, restore, freshness and RPO/RTO evidence |
| P21.07 failover | Evidence schema and qualification validator | Not run | Three-host T23 execution, P20 G5 and P11 G3 closure, sign-off |

The source code is not considered production-qualified until the Rust workspace
build/tests, the live rqlite version/flags, a three-host failure matrix, and the
G6 acceptance criteria all pass. Missing local tools cannot be interpreted as
passing tests.

### P21.01 — Read-only topology discovery (delivered source increment)

- Add `sovereign-ha` with validated HTTPS seed configuration, required private
  CA verification, client certificate identity, paired Basic Auth, bounded
  response bodies, disabled redirects, seed failover, typed topology and
  quorum classification. The client requires both mTLS and ACL credentials to
  match the supplied three-node service template. rqlite's advertised `api_addr`
  is treated as metadata only (it may be HTTP-labelled or absent for an
  unreachable node); the client never follows it.
- Add `sovereign ha status` as a read-only CLI command. It only reads
  `/nodes?ver=2`; it does not execute SQL or mutate membership.
- Add tests for healthy, degraded, loss-of-quorum, stale leader, missing member,
  read replica, ambiguous leaders, hostile advertised addresses, HTTPS-only
  seed parsing, ACL rejection, redirect refusal, bounded responses and seed
  failover.
- Add a pinned rqlite installer and one-voting-node-per-host systemd template.
- Add node ACL example and operator guide; the `status` identity is read-only,
  the `join` identity is separate, and private keys/passwords are not embedded
  in the repository.

**P21.01 status:** source and test definitions added. Static contract checks
are wired into CI. Rust tests and compilation cannot be executed in the current
environment because the Rust toolchain is absent; no live rqlite cluster was
available for mTLS, bootstrap or quorum qualification.

### P21.02 — Node lifecycle and provisioning

- Add a typed `RqliteNodeAdminPort`; implement safe preflight, initial bootstrap,
  join, drain, and remove as separate audited commands.
- Require a durable operator intent and explicit confirmation for membership
  changes. Never auto-remove an unavailable voter.
- Enforce node ID immutability and advertised-address stability. Detect
  address/identity drift before making membership API calls.
- Require `status`, `ready`, `join`, and `remove` as separate least-privilege
  ACL identities. No application runtime receives the `all` permission.
- Add deterministic lifecycle saga checkpoints and crash recovery; do not hide
  ambiguous join/remove outcomes behind blind retries.

**P21.02 source increment:** `NodeProvisionSpec` validates the three-node
inventory (unique IDs, API/Raft addresses and distinct failure domains), writes
immutable node identity/environment files with private permissions, and emits
separate initial-bootstrap and existing-cluster read-replica configurations.
The default replacement unit joins with `-raft-non-voter` and a dedicated
`join-read-only` ACL identity; it does not set `-bootstrap-expect`. The CLI
journals join intent, verifies visible/reachable non-voting membership, requires
an operator-supplied HTTPS API origin matching the candidate's advertised
host/port, and blocks promotion until `/readyz?sync&timeout=4s` reports node,
leader, store and sync readiness. Promotion is journaled and independently
verified as a four-voter state; only then can a verified promotion authorize
demotion of a reachable non-leader old voter. Removal requires a separate
verified drain attestation. Pending operations and topology-only reconciliation
are exposed; ambiguous membership writes are never retried automatically.
The process stop/drain remains a host-side action and is not falsely represented
as a remote operation. Live rqlite/systemd and host-drain qualification remain
open.

### P21.03 — Storage compatibility boundary

Before writing the adapter, enumerate every `StoragePort` method and classify
it as:

1. one SQL statement;
2. an atomic multi-statement rqlite request;
3. a multi-step operation requiring a different domain-level atomicity design;
4. a local file operation that must stay outside rqlite (backup, compaction,
   integrity check, key material, local cache).

Then:

- Split the present broad SQLx-oriented persistence implementation behind
  operation-level ports without breaking the existing SQLite adapter.
- Prove that lease claim, compare-and-swap fencing, inbox/outbox, audit append,
  job transitions and remote command receipts can be expressed as atomic
  requests without explicit transaction statements.
- Verify trigger and foreign-key behavior on every voting node (`-fk` is set
  on all members).
- Reject SQL operations that are non-deterministic across replicated
  statement execution or depend on node-local state/time/randomness. Generate
  IDs and timestamps at the application boundary and replicate the values.
- No direct SQL file access, local SQLite connection pool, `VACUUM INTO`,
  migration runner, or backup reader may be pointed at an rqlite data directory.

If any correctness-critical operation cannot be expressed safely, keep it on
single-node SQLite or redesign the operation before HA activation. Do not weaken
the existing state machine to make the adapter easier.

**P21.03 source increment:** `RqliteTransport` provides bounded parameterized
Strong-consistency read batches and non-retried Raft-atomic mutation batches;
`RqliteOperationStore` installs v2 request receipts and applies code-authored
mutations with the receipt in the same transaction. Each receipt binds the
request UUID to a SHA-256 fingerprint of the operation and ordered SQL/parameter
payload; a reused UUID with different content is rejected, and uncertain writes
can be reconciled from the exact receipt without resending. The companion
`p21-storage-adapter-inventory.md` enumerates 172 `StoragePort` and 29
`JobPort` async methods from the source declarations. This is a compatibility
boundary, **not** a complete adapter: none of the 201 methods is claimed
migrated, and the daemon composition roots still construct the SQLite adapter.
Existing SQLx sagas, triggers, job FSM, outbox/inbox, secrets, audit, and remote
side effects still require method-level mappings and behavioral tests.

### P21.04 — Data bootstrap and migration

- Freeze authoritative writes and prove the single-node source is quiescent.
- Take a consistent, verified SQLite snapshot and record schema version,
  database identity, table counts, critical aggregate checksums and audit high
  watermarks.
- Use rqlite's supported boot/load mechanism; initial SQLite boot is a
  single-node bootstrap operation, then the remaining voters join and catch up.
- Verify all schema objects, foreign keys, triggers, row counts, high-water
  marks, durable job/lease fences, secrets ciphertext and audit append-only
  behavior before opening writes.
- Advance the data epoch so stale former primaries and old backups cannot
  re-enter as writers.
- Preserve the original SQLite snapshot as a read-only rollback artefact.
  Rollback means controlled restore/cutback with writes stopped, never dual
  writing to both stores.

**P21.04 source increment:** `prepare_sqlite_snapshot` requires a bounded,
non-symlink source and explicit write-freeze attestation, checks integrity,
foreign keys, migration version, schema digest, table counts and `data_epoch`,
then uses `VACUUM INTO` to create a snapshot. It reopens the exact snapshot and
recomputes integrity, foreign keys, schema digest, migration version, PRAGMA
identity, table counts and `data_epoch`, rejecting any difference from the
pre-snapshot observations. Snapshot/manifest publication uses a private staging
directory and atomic rename. `RqliteMigrationClient`
boots only an empty, isolated, single-voter target through `/boot`, rechecks
schema metadata, row counts and integrity, then advances `data_epoch`. The
freeze attestation is an operator assertion, not proof that all remote writers
are stopped. Audit high-water marks, trigger/FK parity, secrets ciphertext and
business aggregate checksums still need independent source/target comparison.

### P21.05 — Multi-daemon coordination and fencing

- Permit multiple Sovereign daemon instances to observe the same HA storage,
  but only allow side effects after durable job claim with a cluster-wide
  fencing token.
- Every side-effect adapter must carry the job ID, attempt fence, server ID,
  step identity and idempotency key to the target agent. A lost quorum or
  uncertain commit must park/reconcile, not repeat an external effect.
- No host-local lock is considered a cluster lock. No process-local leader
  boolean is authoritative.
- Enforce one logical active scheduler per target scope by the durable job
  claim protocol; duplicate schedulers are a tested operating condition.

**P21.05 source increment:** `RqliteFencingStore` provides unique claim IDs,
monotonically increasing resource tokens, conservative lease checks with a
clock-skew margin, renewal and release-without-delete; `FencedEffectContext`
defines the job, attempt, server, step and idempotency identity required at a
target. However, the existing `JobPort`, daemon, agent command payloads and
remote target persistence have not been integrated to require and durably
reject stale distributed tokens at the point of every external effect. A
central validation read before a remote operation is a time-of-check/time-of-use
race and is not sufficient. P21.05 is therefore incomplete; multi-daemon
side effects must remain disabled.

### P21.06 — Backup, restore and disaster recovery

- Add rqlite-aware consistent backup through the supported API; backups include
  cluster metadata, schema/engine version and committed log position where
  available.
- Restore to a fresh isolated cluster and verify data epoch, schema and
  business invariants before promotion.
- A restored or stale cluster cannot rejoin as a writer without explicit
  epoch-safe re-enrollment.
- Preserve independent encrypted off-cluster backups; three Raft replicas are
  not a backup strategy.

**P21.06 source increment:** the backup client retrieves a database snapshot
through rqlite's backup API, inspects that snapshot with a read-only SQLite
connection (integrity, foreign keys, migration version and epoch), hashes it,
and writes a `.sovdr` encrypted bundle with metadata. The restore client
requires a fresh one-node target, verifies the authenticated bundle/member
hash, uses `/boot`, checks database metadata/integrity and advances the epoch.
The stream-error trailer behavior and exact backup consistency semantics remain
unverified against the pinned binary. The backup must be stored off-cluster by
an independent retention system; no scheduler/object-store uploader is
implemented here.

### P21.07 — Fault, failover and production qualification

Test at least:

- Kill the leader before and after a committed response.
- Kill one follower; verify writes continue through the remaining quorum.
- Kill two voters; verify writes fail closed and never use local SQLite.
- Partition the network 2–1; only the majority side may commit writes.
- Pause/restart a voter; verify catch-up before it is counted reachable.
- Crash after a job claim, after a state write, and after an external effect but
  before receipt acknowledgement.
- Rotate API and node-to-node certificates; reject expired, wrong-CA and
  wrong-identity certificates.
- Reconfigure a node address with quorum; test missing quorum refusal.
- Restore a backup to a fresh cluster; reject stale epoch and schema-too-new.
- Run a sustained mixed workload and compare p50/p95/p99 with the P20 baseline.

**P21.07 source increment:** a strict evidence schema and validator are added
under `docs/evidence/` and `scripts/verify-p21-evidence.py`. The provided
example intentionally marks every live scenario `not_run`; it is a template,
not passing evidence. No three-host cluster, network fault injection, or 72-hour
soak was available in this environment. G6 remains open.

---

## 4. Invariants

- **HA-1 — Single authority:** there is one Raft-backed commit history; no
  local SQLite fallback writes in HA mode.
- **HA-2 — Quorum safety:** writes require rqlite's consensus path; Sovereign
  never fabricates quorum or claims a minority partition is writable.
- **HA-3 — Fencing:** stale job/agent attempts cannot mutate durable state or
  cause duplicate external effects.
- **HA-4 — Determinism:** replicated SQL contains application-generated
  timestamps, IDs and values; node-local nondeterminism is prohibited.
- **HA-5 — Read freshness:** state-machine decisions use a documented
  Strong read path; weak reads are opt-in only for non-authoritative
  dashboard views.
- **HA-6 — No file access:** rqlite's managed SQLite files are never mutated
  or opened by SQLx, migration or backup code.
- **HA-7 — Membership is audited:** join, remove, promote and demote require
  durable intent, quorum checks, operator authorization and evidence.
- **HA-8 — Secrets:** TLS keys, ACL passwords and application secrets remain
  in the existing secret-delivery model; no secret is printed in logs/CLI
  envelopes or stored in world-readable files.
- **HA-9 — DR independence:** backups are independent from live voter disks;
  restore is epoch-guarded.
- **HA-10 — Honest status:** HA is not enabled or marketed as production-ready
  until failover, partition, restore and upgrade tests have passed on separate
  physical/virtual hosts.

---

## 5. Test family T23 and gate G6

| Test family | Required evidence |
|---|---|
| T23.01 topology | Unit tests for membership, leader, voter, read-replica, quorum, stale/missing/ambiguous topology |
| T23.02 transport | TLS chain, mTLS rejection, ACL denial, no redirect credential leak, timeout, seed failover and bounded response |
| T23.03 lifecycle | bootstrap, join, node replacement, address change, remove, crash recovery, operator authorization |
| T23.04 storage semantics | SQL request atomicity, CAS/fencing, trigger/FK parity, deterministic replicated values, audit append-only behavior |
| T23.05 migration | snapshot/bootstrap/catch-up, row counts, checksums, schema, epoch and cutback refusal matrix |
| T23.06 consensus faults | leader loss, one-follower loss, two-voter loss, 2–1 network partition, recovery and log catch-up |
| T23.07 backup/restore | encrypted off-cluster backup, fresh-cluster restore, stale-epoch refusal, integrity |
| T23.08 scale | mixed workload against P20 baselines; leader write latency and follower read behavior |

**G6 acceptance:** all T23 tests pass in CI and on a three-host qualification
environment; P20 G5 and P11 G3 evidence is closed; no correctness invariant is
waived; restore succeeds into an empty cluster; a two-voter loss is proven to
fail closed; and one-voter loss is proven to preserve writes without stale
leader acceptance. The feature remains `partial` until G6 is signed off.

---

## 6. Explicit non-goals

- No Kubernetes requirement or operator.
- No multi-region synchronous Raft cluster as the default profile.
- No read-replica scale-out in the first release.
- No automatic voting-node reaping.
- No queued writes for correctness-critical control-plane mutations.
- No blind conversion of existing SQLx calls into arbitrary HTTP SQL strings.
- No cross-database dual-write or local SQLite fallback during quorum loss.
- No claim that three replicas replace independent DR backups.

---

## 7. 2026-11-25 source-review addendum

The latest continuation adds a distinct `/agent/commands/{id}/authorize`
endpoint. It checks the authenticated agent instance/epoch, dispatched command,
current job fence and live leases in one SQLite query immediately before the
agent crosses its local side-effect boundary. Agent polling remains a delivery
hint and the existing command inspection route remains available for recovery.

The agent also records a private durable per-job attempt high-water mark before
execution. It rejects a lower attempt token after restart and binds each record
to server and job identity. This prevents an older retry of the same job from
being accepted after a newer attempt has been observed by that agent home. It
is **not** a global resource-level token: unrelated jobs are not globally
ordered, and external side-effect targets do not all enforce a shared fence.
P21.05 remains incomplete until `RqliteFencingStore` is part of dispatch and
every effect target rejects stale resource tokens.

Migration and DR restore now compare-and-swap the `data_epoch` value and verify
the returned epoch; both post-boot paths reject foreign-key violations. The
transport exposes only Strong reads to correctness-critical paths while
read replicas may exist. Strong reads are expensive and are not intended for
high-throughput application listings.

The backup transport now creates a private, create-once file and checks the
advertised Content-Length when present. A remaining protocol gap is explicit:
reqwest 0.12 does not expose the HTTP trailer frames used by rqlite's
`X-Stream-Error` backup error signal. Integrity and FK checks do not prove that
this trailer was absent. Replace the transport with a trailer-aware client or
qualify an equivalent vendor-supported completion signal before G6.

The current static verifier reports P21 **90/90**. This is source-contract
verification only; no Rust compiler/toolchain, Docker daemon or `rqlited` binary
is present in the working environment. G6 remains `not_run`, and this source
archive is not production approval.


## 7.1 2026-11-25 migration freeze guard

File-backed `SqliteState::open` and `open_existing` now acquire a shared
nonblocking kernel `flock` on the database's adjacent private migration-lock
file. The lease is retained by the state object and its clones for their full
lifetime. HA snapshot preparation requires the matching exclusive lock and
therefore refuses to snapshot while any guarded Sovereign state handle is
active. The exclusive lock remains held through `VACUUM INTO`, metadata
revalidation, and durable marker publication.

After successful preparation, a freeze marker persists across process restarts.
New guarded SQLite state opens fail closed until an operator explicitly thaws
the source after an aborted/rolled-back cutover. `ha inspect-migration-freeze`
returns the marker and freeze UUID. `ha thaw-migration` requires that exact UUID,
an actor, a reason, and `THAW SQLITE WRITERS`; it fsyncs an append-only private
JSONL audit record before deleting the marker. There is no automatic thaw after
`/boot` or on process restart.

This is not a universal writer stop: direct SQLx connections, file-backed pools
injected through `from_pool`, third-party processes and external services do
not acquire the shared lease. The operator attestation and complete external
writer inventory therefore remain mandatory. P21.04 cannot be accepted until
those access paths are eliminated or included in an enforceable freeze, and a
real migration/cutback drill passes.
