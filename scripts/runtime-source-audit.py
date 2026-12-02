#!/usr/bin/env python3
"""Create a deterministic provenance/inventory report for Sovereign and Kiri ZIPs.

This script does not extract archives or execute repository code. It rejects
unsafe/ambiguous ZIP paths and records archive SHA-256 digests so an audit can
be tied to exact uploaded source snapshots.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import stat
import sys
import zipfile
from pathlib import Path, PurePosixPath
from typing import Any

TEST_ATTR = re.compile(r"#\s*\[\s*(?:tokio::)?test\b")


def sha256_file(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def safe_member_name(name: str) -> bool:
    if not name or "\\" in name or name.startswith("/"):
        return False
    raw_parts = name.rstrip("/").split("/")
    if any(part in ("", ".", "..") for part in raw_parts):
        return False
    path = PurePosixPath(name)
    if path.is_absolute() or any(part in ("", ".", "..") for part in path.parts):
        return False
    # Reject Windows drive/prefix-like first components even on Unix.
    if path.parts and re.match(r"^[A-Za-z]:", path.parts[0]):
        return False
    return True


def inspect_zip(path: str, label: str) -> dict[str, Any]:
    with zipfile.ZipFile(path, "r") as archive:
        infos = archive.infolist()
        seen: set[str] = set()
        rust_files: list[zipfile.ZipInfo] = []
        manifests: list[str] = []
        suspicious: list[str] = []
        archive_uncompressed = 0
        for info in infos:
            if not safe_member_name(info.filename.rstrip("/")):
                suspicious.append(f"unsafe path: {info.filename!r}")
                continue
            if info.filename in seen:
                suspicious.append(f"duplicate path: {info.filename!r}")
            seen.add(info.filename)
            if info.is_dir():
                continue
            archive_uncompressed += info.file_size
            mode = (info.external_attr >> 16) & 0xFFFF
            if stat.S_ISLNK(mode):
                suspicious.append(f"symlink entry: {info.filename!r}")
            if info.filename.endswith(".rs"):
                rust_files.append(info)
            if info.filename.endswith("Cargo.toml"):
                manifests.append(info.filename)

        nonblank_loc = 0
        test_attributes = 0
        read_errors: list[str] = []
        for info in rust_files:
            try:
                source = archive.read(info).decode("utf-8")
            except (UnicodeDecodeError, OSError, zipfile.BadZipFile) as exc:
                read_errors.append(f"{info.filename}: {type(exc).__name__}")
                continue
            nonblank_loc += sum(1 for line in source.splitlines() if line.strip())
            test_attributes += len(TEST_ATTR.findall(source))

        roots = sorted({PurePosixPath(i.filename).parts[0] for i in infos if i.filename})
        return {
            "label": label,
            "archive": Path(path).name,
            "sha256": sha256_file(path),
            "zip_entries": len(infos),
            "regular_files": sum(1 for i in infos if not i.is_dir()),
            "uncompressed_bytes": archive_uncompressed,
            "root_entries": roots,
            "rust_source_files": len(rust_files),
            "rust_nonblank_lines": nonblank_loc,
            "rust_test_attributes_approx": test_attributes,
            "cargo_manifests": sorted(manifests),
            "suspicious_entries": suspicious,
            "source_read_errors": read_errors,
            "git_metadata_present": any(
                p == ".git" or p.startswith(".git/") or "/.git/" in p
                for p in seen
            ),
        }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sovereign", required=True, help="Path to Cloud.zip")
    parser.add_argument("--kiri", required=True, help="Path to kiri-main.zip")
    parser.add_argument("--output", required=True, help="Output JSON path")
    args = parser.parse_args()

    report = {
        "schema_version": 1,
        "purpose": "Exact uploaded source archive provenance and static inventory; not a build or security certification.",
        "sources": [
            inspect_zip(args.sovereign, "sovereign-control-plane"),
            inspect_zip(args.kiri, "kiri-native-runtime-source"),
        ],
    }
    output = args.output
    with open(output, "w", encoding="utf-8", newline="\n") as handle:
        json.dump(report, handle, indent=2, sort_keys=True)
        handle.write("\n")

    failed = False
    for source in report["sources"]:
        print(
            f"{source['label']}: sha256={source['sha256']} "
            f"rust_files={source['rust_source_files']} "
            f"nonblank_loc={source['rust_nonblank_lines']} "
            f"test_attrs~={source['rust_test_attributes_approx']}"
        )
        if source["suspicious_entries"] or source["source_read_errors"]:
            failed = True
            for item in source["suspicious_entries"] + source["source_read_errors"]:
                print(f"  ERROR: {item}", file=sys.stderr)
    print(f"wrote {output}")
    return 2 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
