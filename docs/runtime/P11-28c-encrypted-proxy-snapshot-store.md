# P11.28c — Encrypted, crash-safe proxy rollback snapshot store

**Status:** source implementation added; Rust execution and host integration pending
**Baseline:** Slice 26 / P11.28b source tree
**Scope:** host-local immutable snapshot blobs only. This increment does not activate public proxy routes.

## 1. Purpose and ordering contract

P11.28b stores a snapshot UUID and plaintext SHA-256 in the SQLite operation journal, but deliberately does not store the prior Caddy/Nginx configuration bytes. P11.28c adds the missing host-local blob store.

The only safe prepare ordering is:

1. Acquire the journal's host/hostname lease and validate the exact transaction fence.
2. Read the complete pre-change proxy configuration and identify the prior managed route state.
3. Calculate the prior whole-config SHA-256; validate that the `Prepared` receipt carries the same value.
4. Invoke the P11.28d `persist_prepared_with_snapshot` helper. It acquires the store's cross-process maintenance guard, persists the encrypted snapshot with `SnapshotStore::put(&guard, identity, bytes, receipt.previous_config_sha256)`, then retains the same guard until the journal `Prepared` row commits.
5. `put` fsyncs the blob, atomically publishes the final name without replacement, fsyncs the directory, reopens the published file and authenticates/decrypts it, then compares the exact plaintext bytes and digest.
6. Only after step 5 succeeds may the caller persist the `Prepared` receipt and snapshot UUID/digest through `RemoteProxyJournalPort`. P11.28d adds `persist_prepared_with_snapshot`, which performs the snapshot write and that journal call while retaining one cross-process maintenance guard.

A crash before step 6 can leave an unreferenced complete blob. It cannot leave a journal row claiming a snapshot whose `put` call never returned successfully. A crash after step 6 is recoverable because the journal identity resolves to a durable encrypted blob.

## 2. Blob format and cryptographic properties

The version-1 binary envelope contains:

| Field | Encoding | Purpose |
|---|---|---|
| Magic | 8 bytes `SVPXSNAP` | Format identification |
| Version | u16, big-endian | Forward-compatible parsing |
| Key ID length | u16, big-endian | Bounded key selection |
| Nonce | 24 bytes | XChaCha20-Poly1305 nonce |
| Plaintext length | u64, big-endian | Bounded allocation and truncation detection |
| Plaintext digest | 32 bytes | SHA-256 integrity binding |
| Key ID | 1–64 ASCII bytes | Historical key lookup |
| Ciphertext + tag | bounded | Authenticated encrypted configuration |

AEAD associated data includes the complete fixed header, key ID, operation UUID and snapshot UUID. Copying a valid blob to a different operation/snapshot filename therefore fails authentication. The plaintext SHA-256 from the `Prepared` receipt is checked before encryption and after authenticated decryption.

Encryption is mandatory. `SnapshotKeyProvider` is an external host key-management seam with `current_key()` for writes and `key_by_id()` for reads. The provider must return exactly the requested key ID. Keys are 256-bit and wrapped in zeroizing memory. The crate does not read keys from environment variables or config files and does not invent a default key. Provider implementation, key provisioning, rotation policy and revocation/backup handling remain external integration work.

## 3. Filesystem hardening and durability

- The root must be an absolute normalized path. Every component is traversed using a pinned directory descriptor and `openat` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`; no caller path is used after root open.
- The final root must be a directory owned by the service effective UID with group/other permission bits clear (mode 0700 or stricter).
- Blob names are derived only from canonical non-nil operation/snapshot UUIDs; no caller-controlled path fragments are accepted.
- Temporary files use random UUID names, `O_CREAT | O_EXCL | O_NOFOLLOW`, and mode 0600.
- The complete encrypted file is `fsync`'d before atomic no-replace publication using `linkat`; the temporary link is then removed and the directory is `fsync`'d. A crash between publish and temp cleanup can leave a second hard link; reads allow at most that single publication alias, and stale-temp GC removes the alias.
- Reads use `openat(O_NOFOLLOW | O_NONBLOCK)`, require a regular file owned by the service UID with private mode and bounded link count/size, compare metadata before and after read, authenticate the AEAD envelope and verify the plaintext digest.
- Per-blob plaintext size is configurable up to a hard 64 MiB ceiling. Default maximum is 8 MiB.
- Existing blobs are immutable. A repeated identical `put` is idempotent; reusing an identity for different plaintext returns a conflict. The final path is never overwritten.

## 4. Garbage collection contract

`collect_garbage` requires an authoritative retained-identity set built from the journal. That set must include all `Intent`/`Prepared`/`NeedsOperator` operations, committed/restored operations inside the configured audit or rollback retention window, and any explicit operator pins. The caller must acquire the store's host-level maintenance guard before it builds the set and execute collection while retaining that guard. P11.28d makes the guard mandatory in the `put`, `delete` and `collect_garbage` APIs, so the snapshot-to-journal pin window and the journal-scan-to-GC window serialize on one kernel lock inode.

GC is bounded to at most 1,024 deletions per invocation and refuses to scan directories with more than 10,000 entries. It deletes only old, syntactically valid, unreferenced snapshots that still pass authenticated read/integrity checks. Malformed files, symlinks, corrupt envelopes, unsafe ownership/mode and unexpected link-count entries are skipped. Stale `.tmp-<uuid>` files are removed only after the requested age threshold. The crate does not guess which journal records are safe to delete. P11.28d adds a reusable snapshot-to-journal prepare helper, but no authoritative retention scanner or automatic production GC is enabled. The maintenance lock is an API-enforced primitive, not proof that a production journal scanner currently holds it across the actual SQL query.

## 5. Failure and crash matrix

| Failure point | On-disk state | Required recovery |
|---|---|---|
| Before temp creation | No blob | Retry capture |
| During temp write | Partial `.tmp-*` file | Never referenced; stale-temp GC after grace period |
| After temp fsync, before publish | Complete temp only | Retry; stale-temp GC if abandoned |
| After final link, before temp unlink | Complete final plus temp hard link | Final is valid; read permits exactly the publication alias; GC removes stale temp alias |
| After temp unlink, before directory fsync | Complete final may not survive power loss | `put` has not returned; no `Prepared` journal write is allowed |
| After directory fsync, before readback | Durable final blob | Recovery verifies by `read` before journal prepare |
| After verified `put`, before journal `Prepared` | Durable orphan blob | Journal remains `Intent`; coordinator must inspect remote operation and either reuse exact capture or remove after retention checks |
| After journal `Prepared` | Journal references durable blob | Recovery opens, authenticates and verifies exact snapshot before commit/restore |
| Key unavailable or AEAD/digest mismatch | Blob remains untouched | Fail closed and set operator hold; never fall back to plaintext or a new key |

## 6. Tests authored

Rust unit tests cover encrypted round-trip/idempotent writes, wrong digest rejection before mutation, operation/snapshot identity substitution, symlink blob rejection, ciphertext tampering, concurrent identical puts, root symlink rejection, retained-snapshot GC safety, cross-handle lock serialization, wrong-root guard rejection, lock-file symlink rejection and historical-key reads after rotation.

These tests are authored but have not been executed in this environment because `cargo`, `rustc`, `rustfmt` and `clippy-driver` are absent. Static verification does not claim Rust compilation or runtime qualification.

## 7. Explicitly not delivered

- A production `SnapshotKeyProvider` backed by the Sovereign host identity/key service.
- Wiring from the P11.28 host handler to the store and journal.
- A lock protocol coordinating journal retention scans with GC across multiple host processes.
- Caddy Admin API and Nginx file-based prepare/commit/restore adapters.
- Authenticated mTLS receipt transport or P11.27b gateway integration.
- Running worker generation readback, external probes or coordinator-driven recovery.
- Rust toolchain qualification, Linux crash/power-cut tests or multi-host G3 qualification.

**Production gate:** P11.28 remains incomplete. Public proxy traffic promotion remains disabled.
