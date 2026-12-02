# P11.28d — Cross-process snapshot maintenance lock

**Status:** source increment implemented; Rust execution and invocation from the production host handler pending
**Baseline:** P11.28c source archive (Slice 26 lineage)
**Scope:** enforce a single host-local lock domain around snapshot mutation and garbage collection, and provide an async helper that pins a durable snapshot through `RemoteProxyJournalPort`. This does not activate Caddy/Nginx routes.

## 1. Failure addressed

P11.28c exposed a retained-set GC API but relied on callers to coordinate journal reads and snapshot mutations externally. That left two race windows:

- A newly persisted snapshot could exist after the GC process had scanned journal references but before the `Prepared` row committed. GC might classify the not-yet-pinned blob as an orphan.
- A deletion or another maintenance pass could overlap a retained-set scan, invalidating the scan's assumptions.

A comment saying "hold a lock" is not a lock. P11.28d makes the maintenance guard a required argument to every API that mutates snapshot namespace state.

## 2. Implementation

`SnapshotStore::lock_maintenance(timeout)` opens the fixed `.maintenance.lock` entry relative to the pinned root using `openat` with `O_NOFOLLOW | O_CLOEXEC`. The lock file must be an empty, regular, service-UID-owned, single-link file with owner read/write and no group/other/execute permissions. The directory is synced before the lock is acknowledged.

The method acquires an exclusive nonblocking kernel `flock`, retries interrupted calls, sleeps briefly on contention and returns a distinct timeout error. The timeout is bounded to 1 ms–30 seconds. The returned non-cloneable `SnapshotMaintenanceGuard` owns the locked descriptor and is bound to the root and lock device/inode pair. It is released when the descriptor closes; the lock file itself is permanent and is never unlinked by GC.

The API requires the guard for:

- `put`: acquire before the host captures/persists its rollback blob and retain through the SQLite `Prepared` snapshot-reference commit;
- `delete`: serialize authorized removal with journal pin updates and GC;
- `collect_garbage`: acquire before querying the journal for all retained identities and retain through the delete/fsync pass.

Before any mutation or collection, the store checks that the guard belongs to the exact pinned root and that the path still names the locked inode. A guard from another store root is rejected. GC explicitly preserves `.maintenance.lock`.

## 3. Key rotation coverage

The crate already supports an external key provider with `current_key` and exact historical `key_by_id` lookup. A new Rust test writes one snapshot with `test-key-v1`, rotates the active writer key to `test-key-v2`, and verifies that both historical and current blobs remain decryptable. This validates the expected provider contract in a test double; it does not supply a production Sovereign key provider or rotation/backup/revocation operations.

## 4. Journal handoff helper

`persist_prepared_with_snapshot` is an async coordinator primitive using the existing `RemoteProxyJournalPort`. The caller must already have recorded `Intent` and claimed the operation lease. The helper validates the transaction and prepared receipt, checks the lease's operation identity/fence, acquires the maintenance lock with `spawn_blocking`, persists the encrypted blob with a second bounded blocking-pool task, then awaits `persist_remote_proxy_prepared` while the same guard remains alive. It explicitly drops the guard only after the journal call returns.

If the journal call fails or its result is ambiguous after blob publication, the helper deliberately leaves the immutable blob in place. It does not delete it because the database may have committed despite a lost response. Recovery must inspect the journal before any cleanup. The helper does not create/claim/renew the lease, capture the proxy configuration itself, implement a host HTTP handler, or call Caddy/Nginx. The production host handler must invoke it while holding the operation lease and after obtaining the exact prior-state bytes.

## 5. Tests authored

Four new Rust unit tests cover:

1. Independent store handles contend on the same kernel lock, time out and acquire after release.
2. A guard from a different root cannot authorize GC.
3. A symlink substituted for the lock file is rejected.
4. Historical snapshots remain readable after active-key rotation.

The original eight P11.28c tests remain in place. All 12 Rust tests are **authored but not executed** in this environment because `cargo`, `rustc`, `rustfmt` and `clippy-driver` are unavailable.

## 6. Critical integration requirement

The future host coordinator must hold one guard across this exact sequence:

`claim journal operation lease -> capture exact prior config and validate receipt -> helper acquires maintenance guard -> SnapshotStore::put(&guard, ...) -> SQLite persist Prepared -> release guard`

For GC it must hold the same guard across:

`acquire guard -> query every retained journal snapshot reference (including NeedsOperator and policy-retained terminal rows) -> collect_garbage(&guard, retained, ...) -> release guard`

This crate does not yet perform those SQL calls. It only makes bypassing the lock at the snapshot mutation API impossible. The lock does not replace the operation-specific journal lease or its fencing token.

## 7. Qualification boundaries

- The new 28d source verifier and inherited P09–P11 source/SQLite verifiers can inspect source and execute migrations, but they cannot prove Rust behavior.
- `flock` behavior, crash/power-loss behavior, filesystem semantics, cross-user attack resistance and lock contention under production load require Linux integration tests.
- A production `SnapshotKeyProvider`, key provisioning/rotation/recovery/revocation and secure backup remain pending.
- Actual host-handler invocation, authoritative retained-reference enumeration and production GC orchestration remain pending; the reusable snapshot-to-journal prepared helper is present but not yet called by the deployment path.
- Caddy/Nginx prepare, commit, readback and restore adapters, mTLS authenticated receipts, Slice 33 gateway integration and external traffic probes remain pending.

**Qualification:** The increment is not production-qualified until Rust compilation/tests and Linux lock/crash integration tests pass.

**Verdict:** a required cross-process snapshot mutation/GC lock contract is now implemented. P11.28 and P11 remain incomplete. Public proxy promotion and automatic production GC remain disabled.
