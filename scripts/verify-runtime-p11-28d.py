#!/usr/bin/env python3
"""P11.28d cross-process snapshot lifecycle lock source-contract verifier.

Static source gate only. It does not execute Rust, prove kernel flock behavior
on a production host, or qualify the journal/host-handler integration.
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "crates/sovereign-proxy-snapshot/src/lib.rs"
MANIFEST = ROOT / "crates/sovereign-proxy-snapshot/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
OLD_VERIFY = ROOT / "scripts/verify-runtime-p11-28c.py"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28d-snapshot-maintenance-lock.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for path in (SOURCE, MANIFEST, LOCK, OLD_VERIFY, RUNNER, DOC, PLAN, CHANGELOG):
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not SOURCE.is_file():
    print("FAIL required P11.28d source missing")
    sys.exit(1)

source = SOURCE.read_text()
manifest = MANIFEST.read_text() if MANIFEST.is_file() else ""
lock = LOCK.read_text() if LOCK.is_file() else ""
old_verify = OLD_VERIFY.read_text() if OLD_VERIFY.is_file() else ""
runner = RUNNER.read_text() if RUNNER.is_file() else ""
doc = DOC.read_text() if DOC.is_file() else ""
plan = PLAN.read_text() if PLAN.is_file() else ""
changelog = CHANGELOG.read_text() if CHANGELOG.is_file() else ""

# Lock object, filesystem identity, and kernel semantics.
check("guard owns a non-cloneable lock-file descriptor and pinned root identity", all(token in source for token in (
    "pub struct SnapshotMaintenanceGuard", "lock_file: File", "root_device: u64", "root_inode: u64",
    "lock_device: u64", "lock_inode: u64",
)))
check("lock file is opened descriptor-relative with create, no-follow and close-on-exec", all(token in source for token in (
    'cstring_component(".maintenance.lock")', "libc::O_RDWR | libc::O_CREAT", "libc::O_NOFOLLOW", "libc::O_CLOEXEC",
)))
check("lock file must be empty, regular, service-owned, single-link and owner-only", all(token in source for token in (
    "verify_maintenance_lock_file", "metadata.uid() != unsafe { libc::geteuid() }",
    "metadata.mode() & 0o600 != 0o600", "metadata.mode() & 0o177 != 0", "metadata.nlink() != 1", "metadata.len() != 0",
)))
check("kernel exclusive flock is nonblocking and bounded by a 1ms-30s timeout", all(token in source for token in (
    "pub fn lock_maintenance", "Duration::from_secs(30)", "libc::LOCK_EX | libc::LOCK_NB", "SnapshotStoreError::LockTimeout",
)))
check("flock retries EINTR and polls contention without busy-spin", all(token in source for token in (
    "libc::EINTR", "libc::EWOULDBLOCK", "libc::EAGAIN", "thread::sleep(Duration::from_millis(10))",
)))
check("lock-file creation is directory-synced before lock acknowledgement", "self.root.sync_all()?" in source)
check("guard is bound to the exact root device/inode", all(token in source for token in (
    "root_metadata.dev() != guard.root_device", "root_metadata.ino() != guard.root_inode",
)))
check("locked path is reopened no-follow and matched to the held lock inode", all(token in source for token in (
    "guard.lock_device", "guard.lock_inode", "named_metadata.dev() != guard.lock_device",
    "named_metadata.ino() != guard.lock_inode", "libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW",
)))
check("stable lock file is never removed by the GC loop", 'if name == ".maintenance.lock"' in source and "must remain present" in source)

# Enforced snapshot write/delete/GC coordination, including journal handoff.
check("snapshot put requires a maintenance guard and validates it before mutation", "pub fn put(" in source and "guard: &SnapshotMaintenanceGuard" in source and "self.verify_maintenance_guard(guard)?;" in source)
check("snapshot delete requires the same maintenance guard", "pub fn delete(" in source and "guard: &SnapshotMaintenanceGuard" in source and source.count("self.verify_maintenance_guard(guard)?;") >= 3)
check("garbage collection requires and validates the guard before scanning", "pub fn collect_garbage(" in source and "guard: &SnapshotMaintenanceGuard" in source and "self.verify_maintenance_guard(guard)?;\n        if max_deletions" in source)
check("API docs require guard across put-to-journal pin and journal-scan-to-GC windows", all(token in source for token in (
    "retain it through the corresponding journal `Prepared` commit", "acquire it before scanning the journal",
)))
check("maintenance lock cannot be reused against another store root", "maintenance guard belongs to a different snapshot root" in source)
check("all snapshot write tests use the guarded helper", "fn put_snapshot(" in source and "store.put(identity" not in source)
check("async prepared-snapshot helper depends on core journal contract and Tokio", all(token in manifest for token in (
    'tokio = { workspace = true }', 'sovereign-core = { path = "../sovereign-core", version = "0.1.0" }',
)) and all(token in lock for token in ('"sovereign-core"', '"tokio"')))
check("prepared-snapshot helper validates receipt and journal lease identity", all(token in source for token in (
    "pub async fn persist_prepared_with_snapshot(", "receipt.validate_for(transaction)",
    "lease.operation_id != transaction.operation_id", "lease.fencing_token < 1",
)))
check("snapshot write runs on Tokio blocking pool before journal Prepared commit", all(token in source for token in (
    "tokio::task::spawn_blocking", "put_store.put(&guard, identity, plaintext.as_slice(), &expected_sha256)?",
    "journal.persist_remote_proxy_prepared(", "drop(guard);",
)))
check("same maintenance guard is kept alive across the journal await", source.index("journal.persist_remote_proxy_prepared(") < source.index("drop(guard);"))
check("ambiguous journal failure deliberately does not delete the durable snapshot", "blob is deliberately" in source and "must inspect the journal" in source)

# Adversarial tests authored.
tests = re.findall(r"#\[test\]\s*fn\s+([a-zA-Z0-9_]+)", source)
check("four P11.28d tests cover lock contention, wrong root, symlink and key rotation", all(name in tests for name in (
    "maintenance_lock_serializes_independent_store_handles",
    "maintenance_guard_cannot_be_used_for_another_root",
    "maintenance_lock_refuses_symlink_replacement",
    "key_rotation_keeps_historical_snapshots_readable",
)))
check("legacy P11.28c verifier still checks its original test cases", all(name in old_verify for name in (
    "the original eight focused Rust snapshot tests remain authored",
    "gc_never_removes_a_retained_identity",
)))
check("P11 runner invokes and compiles the P11.28d verifier", "verify-runtime-p11-28d.py" in runner)
check("P11.28d doc explicitly leaves Rust/kernel runtime execution unqualified", all(token in doc.lower() for token in (
    "not executed", "not production-qualified", "flock", "journal", "public proxy promotion", "disabled",
)))
check("completion plan preserves pending journal and proxy-adapter integration", all(token in plan for token in (
    "P11.28d", "Caddy/Nginx prepare/commit/readback/restore adapters", "Slice 33 gateway integration",
)))
check("changelog records 28d as lifecycle locking groundwork, not activation", "P11.28d cross-process snapshot maintenance lock (not activated)" in changelog)

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
