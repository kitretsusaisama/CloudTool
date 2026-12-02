#!/usr/bin/env python3
"""P11.28c encrypted rollback snapshot-store source-contract verifier.

This is a static source gate. It does not replace Cargo compilation, Rust unit
execution, crash/power-cut testing, host key-provider integration or live proxy
qualification.
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
CRATE = ROOT / "crates/sovereign-proxy-snapshot"
SOURCE = CRATE / "src/lib.rs"
MANIFEST = CRATE / "Cargo.toml"
WORKSPACE = ROOT / "Cargo.toml"
LOCK = ROOT / "Cargo.lock"
CHANGELOG = ROOT / "CHANGELOG.md"
DOC = ROOT / "docs/runtime/P11-28c-encrypted-proxy-snapshot-store.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"

checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for file in (SOURCE, MANIFEST, WORKSPACE, LOCK, CHANGELOG, DOC, PLAN, RUNNER):
    check(f"required source exists: {file.relative_to(ROOT)}", file.is_file())
if not all(file.is_file() for file in (SOURCE, MANIFEST, WORKSPACE, LOCK)):
    print("FAIL required P11.28c source missing")
    sys.exit(1)

source = SOURCE.read_text()
manifest = MANIFEST.read_text()
workspace = WORKSPACE.read_text()
lock = LOCK.read_text()
changelog = CHANGELOG.read_text()
doc = DOC.read_text()
plan = PLAN.read_text()
runner = RUNNER.read_text()

# Workspace and dependency provenance.
check("snapshot store is a workspace crate", '"crates/sovereign-proxy-snapshot"' in workspace)
check("snapshot store lockfile entry is present", 'name = "sovereign-proxy-snapshot"' in lock)
check("cryptography and zeroizing dependencies are explicit", all(name in manifest for name in (
    'chacha20poly1305 = { workspace = true }', 'zeroize = { workspace = true }',
    'sha2 = { workspace = true }', 'libc = { workspace = true }',
)))
check("mandatory external key provider; no plaintext fallback", all(token in source for token in (
    "pub trait SnapshotKeyProvider", "fn current_key(", "fn key_by_id(",
    "There is no" , "implicit-key mode", "XChaCha20Poly1305",
)))
check("key material is 256-bit and zeroizing", "Zeroizing<[u8; 32]>" in source and "SnapshotKeyMaterial" in source)
check("historical key lookup must return the exact requested key ID", "key.key_id != key_id" in source)

# Encryption envelope and binding.
check("versioned envelope has bounded magic, nonce, digest and tag fields", all(token in source for token in (
    'b"SVPXSNAP"', "FORMAT_VERSION: u16 = 1", "NONCE_BYTES: usize = 24",
    "DIGEST_BYTES: usize = 32", "AEAD_TAG_BYTES: usize = 16",
)))
check("operation and snapshot UUIDs are AEAD associated data", all(token in source for token in (
    "identity.operation_id.as_bytes()", "identity.snapshot_id.as_bytes()", "Payload { msg: plaintext, aad: &aad }",
)))
check("prepared-receipt digest is checked before encryption", "snapshot bytes do not match the prepared receipt digest" in source)
check("authenticated decryption rechecks plaintext size and SHA-256", all(token in source for token in (
    "cipher.decrypt", "actual_digest != digest", "plaintext.len() as u64 != plaintext_len",
)))
check("envelope version, key ID and exact encoded length are validated before decrypt", all(token in source for token in (
    "unsupported snapshot envelope version", "key_len > MAX_KEY_ID_BYTES", "expected_total != blob.len() as u64",
)))
check("snapshot byte limit has 8 MiB default and 64 MiB hard maximum", all(token in source for token in (
    "DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024",
    "MAX_CONFIGURED_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024",
)))

# Filesystem boundary and crash consistency.
check("root path is traversed descriptor-relative without symlink following", all(token in source for token in (
    "open_private_root", "libc::openat", "libc::O_NOFOLLOW", "libc::O_DIRECTORY",
)))
check("private root is service-UID-owned and has no group/other permissions", all(token in source for token in (
    "metadata.uid() != unsafe { libc::geteuid() }", "metadata.mode() & 0o700 != 0o700", "metadata.mode() & 0o077 != 0",
)))
check("blob names use only the canonical operation and snapshot UUIDs", 'format!("{}.{}.snap"' in source and "parse_snapshot_name" in source)
check("temporary files are exclusive, no-follow and mode 0600", all(token in source for token in (
    "libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW", "FILE_MODE: u32 = 0o600",
)))
check("published file is synced before immutable no-replace link publication", all(token in source for token in (
    "file.sync_all()?", "libc::linkat", "libc::unlinkat", "self.root.sync_all()?",
)))
check("published blob is reopened and authenticated before put returns", all(token in source for token in (
    "let (observed, stored_bytes) = self.read(identity)?", "stored_bytes.as_slice() != plaintext",
)))
check("reads use no-follow nonblocking open and reject unsafe file metadata", all(token in source for token in (
    "libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK",
    "private_regular_metadata", "metadata.mode() & 0o400 != 0", "snapshot changed while being read",
)))
check("existing identity is immutable and exact retries are idempotent", all(token in source for token in (
    "Err(error) if error.kind() == io::ErrorKind::AlreadyExists", "existing_bytes.as_slice() == plaintext", "SnapshotStoreError::Conflict",
)))
check("root path creation syncs parent directory entries", "current.sync_all()?" in source)

# Garbage collection guardrails.
check("GC requires caller-supplied retained identity set", "retained: &HashSet<SnapshotIdentity>" in source)
check("GC has explicit deletion and directory scan bounds", all(token in source for token in (
    "MAX_GC_LIMIT: usize = 1024", "entries.len() >= 10_000",
)))
check("GC authenticates candidate snapshots before deletion", "match self.read(identity)" in source and "unlinkat_name(&self.root, &c_name)?" in source)
check("GC skips malformed, unsafe and corrupt entries", all(token in source for token in (
    "report.skipped += 1", "private_regular_metadata", "parse_snapshot_name",
)))
check("temporary publication aliases have dedicated stale cleanup", 'strip_prefix(".tmp-")' in source and "temporary_files_deleted" in source)
check("no GC implementation is wired to journal or automatically enabled", "no authoritative retention scanner or automatic production GC is enabled" in doc)

# Tests and qualification status.
unit_tests = re.findall(r"#\[test\]\s*fn\s+([a-zA-Z0-9_]+)", source)
check("the original eight focused Rust snapshot tests remain authored", all(name in unit_tests for name in (
    "encrypted_round_trip_and_idempotent_put", "wrong_expected_digest_creates_no_snapshot",
    "identity_is_authenticated_not_only_filename_bound", "symlink_snapshot_is_never_followed",
    "tampered_ciphertext_fails_authentication", "concurrent_identical_puts_publish_one_immutable_blob",
    "root_path_symlink_is_rejected", "gc_never_removes_a_retained_identity",
)))
check("tests include ciphertext, identity, symlink and concurrent-write attacks", all(name in unit_tests for name in (
    "tampered_ciphertext_fails_authentication", "identity_is_authenticated_not_only_filename_bound",
    "symlink_snapshot_is_never_followed", "concurrent_identical_puts_publish_one_immutable_blob",
    "root_path_symlink_is_rejected",
)))
check("documentation separates implementation from unverified Rust/runtime qualification", all(token in doc.lower() for token in (
    "authored but have not been executed", "rust toolchain", "production gate", "public proxy traffic promotion remains disabled",
)))
check("completion plan tracks P11.28c while leaving adapters pending", all(token in plan for token in (
    "P11.28a–28j groundwork", "Caddy/Nginx prepare/commit/readback/restore adapters",
)))
check("changelog identifies source-only snapshot work as not wired to activation", "P11.28c encrypted proxy rollback snapshot store (not wired to activation)" in changelog)
check("P11 runner invokes and py-compiles the 28c verifier", "verify-runtime-p11-28c.py" in runner)

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
