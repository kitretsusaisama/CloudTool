#!/usr/bin/env python3
"""Source-contract verifier for P18 disaster-recovery export/import.

This is intentionally not a substitute for cargo test or a live two-host DR
exercise. It checks that the implementation and operator documentation retain
critical fail-closed contracts.
"""
from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PASS = 0
FAIL = 0


def check(name: str, condition: bool, detail: str = "") -> None:
    global PASS, FAIL
    if condition:
        PASS += 1
        print(f"PASS {name}")
    else:
        FAIL += 1
        print(f"FAIL {name}{': ' + detail if detail else ''}")


def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")


fmt = read("crates/sovereign-dr/src/lib.rs")
cmd = read("crates/sovereign/src/commands_dr.rs")
cli = read("crates/sovereign/src/cli.rs")
dispatch = read("crates/sovereign/src/commands.rs")
plan = read("docs/plans/features/18-dr-export-import.md")
runbook = read("docs/disaster-recovery.md")
readme = read("README.md")
llms = read("crates/sovereign/llms.txt")
release = read("docs/release-evidence.md")
soak_plan = read("docs/plans/features/13-observability-release.md")
drill = read("scripts/dr-drill.sh")

# Workspace structure and dependency boundaries.
workspace = tomllib.loads(read("Cargo.toml"))
check("P18 format crate is a workspace member", "crates/sovereign-dr" in workspace["workspace"]["members"])
format_manifest = tomllib.loads(read("crates/sovereign-dr/Cargo.toml"))
format_deps = format_manifest.get("dependencies", {})
check("sovereign-dr declares age encryption", "age" in format_deps)
check("sovereign-dr declares streaming tar/zstd", "tar" in format_deps and "zstd" in format_deps)
check("sovereign-dr stays independent of SQLite and backup sink", not any("sqlite" in name or "backup" in name for name in format_deps))
check("format crate exposes encrypted file-backed writer", "pub fn write_bundle_from_files" in fmt)
check("format crate retains byte fixture compatibility writer", "pub fn write_bundle(" in fmt)
check("format writer stages on output filesystem", "tempfile::tempdir_in(parent)" in fmt)
check("format writer atomically publishes without clobber", "persist_noclobber(out)" in fmt)
check("format writer fsyncs compressed and encrypted files", "compressed_file.sync_all()?" in fmt and "temporary.as_file().sync_all()?" in fmt)
check("format writer requires state.db", '"state.db"' in fmt and "kind=state" in fmt)
check("format writer re-hashes mutable source after streaming", "post_append_hash" in fmt and "changed while exporting" in fmt)
check("format writer refuses symlink/special source members", "symlink_sources" in fmt and "UnsupportedEntryType" in fmt)
check("format reader refuses symlink/special bundle file", "metadata.file_type().is_symlink()" in fmt and "open_regular_file(path)" in fmt)
check("format reader refuses non-regular tar entries", "if !entry_type.is_file()" in fmt)
check("format reader refuses duplicate tar members", "DuplicateMember(path_text)" in fmt)
check("format reader rejects traversal and non-canonical paths", "validate_member_path(&path_text)" in fmt and "PathTraversal" in fmt)
check("format reader rejects undeclared/missing members", "UnlistedMember" in fmt and "MissingMember" in fmt)
check("format reader checks all member size and SHA-256", "metadata.len() != member.size" in fmt and "actual_hash != member.sha256" in fmt)
check("format reader authenticates before exposing members", "copy_authenticated_payload" in fmt and "Ok(OpenedBundle" in fmt)
check("format reader enforces total/per-member caps", "MAX_TOTAL_MEMBER_BYTES" in fmt and "MAX_SINGLE_MEMBER_BYTES" in fmt)
check("format reader enforces member count and manifest cap", "MAX_MEMBER_COUNT" in fmt and "MAX_MANIFEST_BYTES" in fmt)
check("format reader distinguishes wrong passphrase from tamper", "DrError::WrongPassphrase" in fmt and "DrError::Tampered" in fmt)
check("manifest binds key presence", "key_present != has_key" in fmt)
check("manifest constrains config/backup/volume path grammars", "valid_backup_member_path" in fmt and "valid_volume_member_path" in fmt and 'member.path == "config/sovereign.toml"' in fmt)
check("manifest bounds key member before allocation", 'member.path == "master.key" && member.size <= 1024' in fmt)
check("format tests include 10 MiB byte-identical roundtrip", "ten_megabyte_member_roundtrips_byte_identically" in fmt)
check("format tests include wrong passphrase, tamper, traversal, duplicate and symlink", all(x in fmt for x in ["wrong_passphrase_is_distinct", "encrypted_payload_tamper_is_rejected", "writer_rejects_path_traversal_and_duplicate_members", "writer_refuses_symlink_sources"]))

# Migration/version alignment.
migrations = ROOT / "crates/sovereign-storage-sqlite/migrations"
versions = [int(m.group(1)) for p in migrations.glob("*.sql") if (m := re.match(r"(\d+)_", p.name))]
latest = max(versions) if versions else -1
constant = re.search(r"pub const CURRENT_SCHEMA_VERSION: i64 = (\d+);", cmd)
check("P18 schema head matches highest SQLite migration", constant is not None and int(constant.group(1)) == latest, f"command={constant.group(1) if constant else 'missing'} latest={latest}")
check("import path opens existing DB without migration", "SqliteState::open_existing" in cmd)
check("import refuses schema newer than current binary", "schema_too_new" in cmd and "manifest.schema_version > CURRENT_SCHEMA_VERSION" in cmd)
check("manifest schema and data epoch are compared to DB", "actual_schema != manifest.schema_version" in cmd and "actual_epoch != manifest.data_epoch" in cmd)
check("import target DB must be absent or empty regular file", "ensure_fresh_db_target" in cmd and "metadata.len() > 0" in cmd)
check("target destination inspection refuses symlinks and I/O-as-absence", "inspect_restore_destination" in cmd and "refusing symlink restore destination" in cmd and "cannot inspect restore destination" in cmd)

# Export behavior.
check("export uses VACUUM INTO snapshot", "storage.vacuum_into(&snapshot_path)" in cmd)
check("export live guard combines daemon TCP probe and durable active jobs", "daemon_probe(config.as_deref())" in cmd and '"queued" | "running" | "awaiting_approval"' in cmd)
check("live export is refused unless explicitly allowed", "is_live && !*allow_live" in cmd and "dr_host_live" in cmd)
check("live marker and active job IDs recorded", "is_live," in cmd and '"active_job_ids": live_job_ids' in cmd)
check("DR passphrase has minimum length and no insecure default", "MIN_DR_PASSPHRASE_CHARS" in cmd and "SOVEREIGN_DR_PASSPHRASE" in cmd and "change-me" not in cmd.lower())
check("missing master key fails unless --no-key is explicit", "if !*no_key" in cmd and "dr_master_key_missing" in cmd)
check("portable identity is exported unwrapped only inside encrypted bundle", "identity.to_string()" in cmd and '"master.key"' in fmt and "wrapped::wrap" in cmd)
check("optional config/backups/volumes export flags are wired", all(x in cmd for x in ["include_config", "include_backups", "include_volumes"]))
check("declared volumes have a configurable hard cap", "SOVEREIGN_DR_MAX_VOLUME_MB" in cmd and "16384" in cmd)
check("export checks conservative output free space", "estimate_and_check_free_space" in cmd and "disk_full" in cmd and "2x members + 64 MiB" in cmd)
check("export creates DR backup set and per-member artifacts", "BackupScope::Dr" in cmd and "BackupArtifact" in cmd and "create_backup_set" in cmd)
check("export refuses dangling backup rows unless snapshots are included", "dr_backup_export_required" in cmd and "!*include_backups && !backup_inventory.is_empty()" in cmd)
check("export records BACKUP_CREATE audit event", "kind::BACKUP_CREATE" in cmd)
check("output bundle path refuses overwrite", "persist_noclobber(out)" in fmt and "dr_output_exists" in cmd)

# Dry run + import behavior.
dry_export_start = cmd.find("pub async fn dry_run_export")
dry_export_end = cmd.find("pub async fn dry_run_import", dry_export_start)
dry_export_body = cmd[dry_export_start:dry_export_end] if dry_export_start >= 0 and dry_export_end > dry_export_start else ""
check("export dry-run does not snapshot/publish", bool(dry_export_body) and "storage.vacuum_into" not in dry_export_body and "write_bundle_from_files" not in dry_export_body)
check("export dry-run checks optional volume paths without archiving", "estimate_volume_tree" in cmd and "DR export dry-run" in cmd)
check("import dry-run is routed before mutating handler", "dry_run_import(cmd, out).await" in dispatch)
check("export dry-run is routed before mutating handler", "dry_run_export(cmd, out).await" in dispatch)
check("import dry-run validates volume tar content in scratch space", "dr_volume_archive_invalid" in cmd and "validation_root" in cmd)
check("import preflights backup member inventory", "expected_backup_members != actual_backup_members" in cmd)
check("import preflights mount/volume inventory", "expected_volume_members != actual_volume_members" in cmd)
check("import re-wraps master identity under target-local passphrase", "sovereign_secrets_age::wrapped::wrap" in cmd and "read_local_passphrase()" in cmd)
check("wrapped master-key stage is mode 0600", "set_file_mode_0600" in cmd and "options.mode(0o600)" in cmd)
check("config and volume overwrites require explicit force flags", "force_config" in cmd and "force_volumes" in cmd)
check("volume extraction rejects traversal/duplicates/special files", "validate_archive_relative_path" in cmd and "duplicate path" in cmd and "unsupported entry" in cmd)
check("volume extraction canonicalizes tar directory suffix and tests nested roundtrip", "archive_text.strip_suffix('/')" in cmd and "volume_archive_roundtrips_nested_directories" in cmd and "volume_archive_rejects_directory_file_path_aliases" in cmd)
check("volume export caps entries to the importers 100000-entry limit", "volume tree exceeds 100000 entries" in cmd and "volume archive contains more than 100000 entries" in cmd and "entry_count: &mut usize" in cmd)
check("restore updates runtime mount paths", "mount.source = destination.to_string_lossy().to_string()" in cmd)
check("restore audit is written to staged DB as system", 'actor: "system".into()' in cmd and "kind::BACKUP_RESTORE" in cmd)
check("restore audit records jobs_resumed false", '"jobs_resumed": false' in cmd)
check("external members install before DB commit marker", "Install all external members first and the DB last" in cmd and "install_staged_empty_file(&staged_db, &target_db)" in cmd)
check("failed import rolls back already installed external paths", "rollback_installs(&mut installed)" in cmd)
check("import never invokes automatic worker resume", "not automatically resumed" in cmd)
check("CLI exposes export/inspect/import and safety options", all(x in cli for x in ["pub enum DrCmd", "Export {", "Inspect {", "Import {", "allow_live: bool", "no_key: bool", "force_config: bool", "force_volumes: bool"]))

# Operator contract and evidence.
check("DR runbook covers boundaries and RPO/RTO", "RPO" in runbook and "RTO" in runbook and "Caddy certificate" in runbook)
check("DR runbook documents passphrase separation and no-key consequences", "SOVEREIGN_DR_PASSPHRASE" in runbook and "--no-key" in runbook)
check("DR runbook provides export/inspect/import instructions", all(x in runbook for x in ["sovereign dr export", "sovereign dr inspect", "sovereign dr import"]))
source_codes = set(re.findall(r'"(dr_[a-z0-9_]+|schema_too_new|disk_full)"', cmd))
missing_codes = sorted(code for code in source_codes if f"`{code}`" not in runbook)
check("DR runbook refusal table covers every emitted stable code", not missing_codes, ", ".join(missing_codes))
check("two-host drill requires explicit disposable source and target", "DR_SOURCE_HOST" in drill and "DR_TARGET_HOST" in drill and "DESTROYED" in drill)
check("two-host drill runs inspect/import/doctor/systemd/health checks", all(x in drill for x in ["dr inspect", "--dry-run dr import", "dr import", "doctor --level basic", "systemctl start", "DR_HEALTH_URL"]))
check("two-host drill does not pretend to provision/destroy infrastructure", "does not provision or destroy cloud resources" in drill)
check("README and llms guide operators to DR runbook", "disaster-recovery.md" in readme and "disaster-recovery.md" in llms)
check("weekly DR drill is included in release/soak plan", "weekly DR round-trip drill" in soak_plan)
check("release evidence reserves live DR drill fields", "P18 Disaster Recovery Drill Record" in release and "Master identity re-wrap and secret decrypt" in release)
check("phase plan truthfully marks runtime qualification pending", "Rust toolchain" in plan and "Keep G4 open" in plan)

# CLI and shell parsing/document formats.
try:
    tomllib.loads(read("crates/sovereign/Cargo.toml"))
    check("sovereign Cargo.toml parses", True)
except Exception as exc:
    check("sovereign Cargo.toml parses", False, str(exc))
try:
    tomllib.loads(read("crates/sovereign-dr/Cargo.toml"))
    check("sovereign-dr Cargo.toml parses", True)
except Exception as exc:
    check("sovereign-dr Cargo.toml parses", False, str(exc))

if FAIL:
    print(f"\nP18 static verification: {PASS} passed, {FAIL} failed")
    sys.exit(1)
print(f"\nP18 static verification: {PASS}/{PASS} checks passed")
