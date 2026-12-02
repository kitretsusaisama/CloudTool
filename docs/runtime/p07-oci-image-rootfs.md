# P07 — OCI image, layer and rootfs implementation

**Status:** Implemented in source; Rust build and kernel-backed tests still require an external Linux/Rust validation environment.

## 1. Scope

P07 adds the first Sovereign-owned OCI layer and image-rootfs path on top of the P02–P06 runtime contract and process-lifecycle work. It does not yet expose a workload launch endpoint and does not claim that the complete engine is production-qualified.

The implementation is split into two crates. The rootfs/OverlayFS crate is
Linux-only; the OCI metadata and blob-store crate remains platform-neutral at
the product architecture level (its current filesystem backend targets Unix).

- `sovereign-runtime-image`: OCI references/descriptors/config/manifest validation and a SHA-256 content-addressed blob/index store.
- `sovereign-runtime-rootfs`: bounded layer decoding, ownership translation, extracted-layer caching, OCI whiteout metadata, effective rootfs composition, and OverlayFS layout/mount helpers.

Kiri-derived path-resolution and Linux filesystem techniques are retained with attribution in `third_party/kiri/LICENSE` and `third_party/kiri/NOTICE`. The Sovereign-facing store and marker models remain Sovereign-owned.

## 2. Data flow and trust boundaries

```text
OCI reference / manifest / config
              |
              v
      ImageStore record
      - manifest descriptor
      - layer descriptors (base -> top)
      - config DiffIDs (same order)
              |
              v
  verified compressed blobs
      SHA-256 + descriptor size
              |
              v
        LayerStore
      - bounded decoder
      - compressed digest check
      - uncompressed DiffID check
      - path/type validation
      - UID/GID translation
      - whiteout metadata marker
      - atomic directory + done marker
              |
              v
       RootfsStore
      - check each DiffID against image config
      - apply whiteouts against accumulated parent tree
      - copy normal entries from current layer
      - sync and atomically publish effective tree
              |
              v
      OverlayLayout
      - exactly one composed lowerdir
      - per-workload upper/work/merged
```

The control plane must select an `ImageRecord` from `ImageStore`; callers should use `RootfsStore::install_image_record` so they cannot accidentally pair layer descriptors and DiffIDs from different images or in a different order.

The runtime must not execute from an unmarked `.tmp-*` directory, an unmarked digest directory, a layer whose marker is inconsistent, or a rootfs whose composition marker fails validation. The composed root directory itself is synthesized as container-root ownership (UID/GID zero translated through the layer store mapping) with mode `0755`; leaving the broker-created staging directory as host-root `0700` would make the rootfs inaccessible from an unprivileged workload user namespace.

## 3. Image identity

`ImageRecord` keeps both:

- compressed OCI layer descriptors and their SHA-256 digests;
- uncompressed DiffIDs from the image configuration, in the same base-to-top order.

These are different identities. The compressed blob digest authenticates the registry representation. The DiffID authenticates the decompressed tar stream. The extractor enforces both.

A rootfs composition identity includes:

1. composition schema/version;
2. manifest digest;
3. ordered compressed layer digests;
4. ordered uncompressed DiffIDs;
5. ownership-map fingerprint.

The manifest digest cryptographically binds the image configuration descriptor, while the explicit ordered DiffID list makes the extraction-to-config check auditable at the rootfs boundary.

No fabricated or synthetic digest may stand in for a builder or registry digest. A missing or malformed digest is a hard failure.

## 4. Layer extraction policy

The extractor requires `tar >=0.4.46, <0.5`. Version 0.4.45 contains the
upstream fixes for symlink-related permission changes and PAX size override
handling. Version 0.4.46 also includes the fix for PAX-header desynchronization
when multiple extension headers precede a file entry. The lockfile is currently
pinned to 0.4.46; CI must reject downgrades below this floor. The extract target
is created as a private `0700` temporary directory under the broker-owned layer
store and is not exposed to tenant processes while unpacking. This is required
because the tar crate documents that concurrent mutation of an extraction tree
is outside its security model; future broker changes must preserve this
isolation or replace path-based unpacking with a fully descriptor-relative
extractor.

The extractor supports the explicitly listed OCI/Docker-compatible encodings:

- uncompressed tar;
- gzip-compressed tar;
- zstd-compressed tar.

The extractor validates compressed byte count and digest, caps decompressed stream size, entry count, per-file size, path length, symlink-target length and retained whiteout metadata, and computes the DiffID over the complete uncompressed tar byte stream. Layer and rootfs completion markers are read through `O_NOFOLLOW` file descriptors, must be private regular files, and have explicit size ceilings (64 MiB for layer markers; 1 MiB for rootfs markers).

Archive path validation rejects absolute paths, parent traversal, NUL bytes and unsupported path forms. Extraction is confined to a private empty temporary directory. Device nodes and FIFOs are rejected except the legacy OCI 0:0 character-device whiteout representation. Hard links must refer to an already materialized regular file with the expected mapped UID/GID; hard-link destinations replace an earlier entry safely.

Ownership is never copied directly from archive UID/GID into the host namespace. `OwnershipMap` validates the configured container-to-host mappings and translates every archive ID. An ID outside the configured map fails extraction. Layer caches are scoped by a canonical mapping fingerprint so a layer extracted for one mapping is not reused under another.

Directory metadata is applied after all entries are extracted, deepest directories last. This prevents a mode such as 000 or 0555 from blocking extraction of children and avoids applying archive ownership before files have been fully populated.

### Extended attributes

P07 explicitly disables archive xattr unpacking and rejects PAX records that
carry `SCHILY.xattr.*`, `LIBARCHIVE.xattr.*`, `SCHILY.acl.*` or
`LIBARCHIVE.acl.*` metadata. It does not silently install or silently discard
these records. Images using file capabilities, POSIX ACLs, SELinux labels or
user xattrs are rejected until a reviewed allowlist defines namespace-aware
translation and mount-label behavior. Blindly enabling all xattrs is not an
acceptable fix.

## 5. OCI whiteouts and OverlayFS

OCI whiteout markers are retained as typed metadata in the immutable layer completion marker:

- `Remove { path }` removes an entry from the accumulated parent rootfs;
- `Opaque { path }` removes the lower-layer children of a directory while retaining that directory.

All whiteout operations from one layer are applied to the accumulated parent tree **before** ordinary entries from that same layer are copied. This is independent of the order in which tar entries appear. Thus a same-layer file remains present even when its corresponding whiteout marker occurs later in the archive; the whiteout only hides lower-layer content.

The implementation intentionally does not encode OCI whiteouts as ordinary files in extracted layer directories and does not pass raw OCI diff directories as OverlayFS lowerdirs. Linux OverlayFS whiteouts and opaque-directory state are upper-layer mechanisms (for example, the whiteout device/xattr and `trusted.overlay.opaque`); they are not interchangeable with OCI's tar marker names. Sovereign composes OCI layers into one effective rootfs, then supplies that single rootfs as OverlayFS `lowerdir`.

This is a correctness-first choice. It makes OCI deletion and opaque-directory semantics explicit and independently testable. It also adds I/O and storage for materialization. Future optimizations may use reflinks, filesystem snapshots, deduplicated copy-up or a verified native snapshotter, but must preserve the same conformance tests.

## 6. Rootfs composition and durability

`RootfsStore` applies each layer in base-to-top order. It uses descriptor-relative destination operations and a pinned root directory descriptor for all rootfs-relative paths. Symlink resolution remains confined to that root. The composer preserves hard links within the materialized tree, copies regular-file bytes under a global byte budget, preserves basic UID/GID/mode/mtime metadata, and rejects unsupported special nodes.

Publication protocol:

1. create a private `.tmp-<uuid>` directory;
2. apply each layer's verified whiteout metadata;
3. copy that layer's ordinary entries;
4. sync the target filesystem and root directory;
5. rename the completed tree to its digest path;
6. sync the store directory;
7. write and sync a temporary marker;
8. rename the marker into place and sync the store directory again.

A rootfs passes the current provenance check only when both the real directory and a structurally valid completion marker exist. This marker binds the directory name to the image manifest, ordered layers, DiffIDs and ownership-map fingerprint; it is not a cryptographic hash of every materialized file. A post-publication full-tree integrity scan or verity-backed snapshot remains a production gate for offline tamper detection. Recovery removes stale temporary state, removes markers with no completed directory, and quarantines directories without a valid marker. Retention must only remove rootfs objects not referenced by active deployments or rollback records.

The broker must coordinate retention with workload references and active mounts. A mounted lowerdir is never deleted merely because an image tag moved.

## 7. OverlayFS layout

Each workload receives separate `upper`, `work` and `merged` paths. `upper` and `work` must be on the same filesystem. `work` and `merged` must be empty before mount. `lower_dirs` is exactly one path returned by `RootfsStore::verified_path`; raw OCI layer directories are rejected.

The current mount helper uses `nodev,nosuid`. Layout creation accepts a `RootfsStore` plus rootfs digest rather than an arbitrary lower path, verifies the completion marker, and checks that layer/rootfs stores share the same ownership map. Unmount is explicit and retryable; neither the explicit path nor `Drop` uses lazy `MNT_DETACH`, because hiding a still-busy mount must not let callers delete its backing upper/work state. A busy mount remains for broker reconciliation via mountinfo. It does not yet define final `noexec` policy, idmapped mount behavior, SELinux integration, mount propagation rules or the full namespace lifecycle. Those are integration gates before a workload endpoint is enabled.

Unmount failure is an operational state, not permission to delete mount backing directories. The runtime must retain references and retry/inspect rather than remove an active or busy mount.

## 8. Resource ceilings

Default per-layer limits:

| Limit | Default |
|---|---:|
| Compressed blob | 2 GiB |
| Expanded tar stream | 16 GiB |
| Entries | 250,000 |
| One regular file | 8 GiB |
| Encoded path | 4,096 bytes |
| Symlink target | 4,096 bytes |

Default rootfs-composition limits:

| Limit | Default |
|---|---:|
| Layers | 4,096 (hard implementation maximum) |
| Materialized entries | 1,000,000 |
| Copied file bytes | 128 GiB |

These are implementation defaults, not universal safe tenancy quotas. Sovereign admission policy must derive stricter limits from the tenant, host capacity, storage backend and workload class. The runtime must account for temporary extraction bytes, final rootfs bytes, overlay upper bytes and concurrent composition pressure separately.

## 9. P07 validation matrix

The crate-level tests cover the source-level cases below. They must be run on a supported Linux build worker before merging:

- compressed digest and descriptor-size mismatch;
- uncompressed DiffID mismatch;
- raw tar and gzip decoding;
- decompression/entry/path/symlink bounds;
- absolute and parent path traversal;
- symlink-parent escape attempt;
- UID/GID mapping and unmapped ID rejection;
- file, directory and hard-link materialization;
- whiteout before/after same-layer ordinary entry;
- opaque directory replacement;
- base-to-top multi-layer composition;
- empty scratch rootfs;
- rootfs digest binds ordered DiffIDs;
- unmarked temp/directory recovery;
- stale/corrupt completion markers;
- single-lowerdir OverlayFS invariant;
- upper/work same-filesystem requirement;
- busy unmount retains backing state.

Validation commands:

```bash
cargo fmt --all -- --check
cargo check -p sovereign-runtime-image -p sovereign-runtime-rootfs
cargo test -p sovereign-runtime-image -p sovereign-runtime-rootfs
cargo clippy -p sovereign-runtime-image -p sovereign-runtime-rootfs --all-targets -- -D warnings
```

For kernel-backed tests, run on an isolated Linux VM with OverlayFS and the required user-namespace/cgroup capabilities. Do not run destructive mount tests on a developer workstation or production host.

## 10. Remaining gates — do not call P07 production-qualified yet

1. Rust compilation, tests and Clippy have not been executed in the current environment.
2. A full OCI conformance corpus is still required, especially PAX metadata, sparse files, duplicate paths, hard-link corner cases, opaque directories and whiteout edge cases.
3. Xattrs, ACLs, SELinux labels and file capabilities are currently stripped; add a tested allowlist and translation policy.
4. Layer and rootfs completion markers authenticate their recorded inputs, but a post-publication full tree-integrity scan/verity strategy is still needed to detect offline disk modification or latent storage corruption before workload launch.
5. Rootfs retention needs explicit reference pinning across deployments, rollback records and active mounts.
6. Disk reservation and global concurrency budgets must be integrated with Sovereign admission before untrusted image composition.
7. Registry pull/push, signature policy and provenance verification must feed this store through the platform's trusted artifact pipeline.
8. OverlayFS mount/unmount, idmapped mount, mount propagation, rootfs readonly enforcement and crash recovery must be exercised on supported kernels.
9. Performance and storage amplification must be benchmarked against realistic large images and concurrent deployments.

P07 is therefore an implementation slice that establishes the native image/rootfs foundation. It is not yet permission to expose arbitrary image launches to tenants.

## References

- OCI image specification, layer and whiteout semantics: <https://github.com/opencontainers/image-spec/blob/main/layer.md>
- OCI image specification, image config and DiffIDs: <https://github.com/opencontainers/image-spec/blob/main/config.md>
- Linux OverlayFS documentation: <https://docs.kernel.org/filesystems/overlayfs.html>
- Linux `openat2(2)` path-resolution constraints: <https://man7.org/linux/man-pages/man2/openat2.2.html>
- Linux `mount(2)` and filesystem mount semantics: <https://man7.org/linux/man-pages/man2/mount.2.html>
