#!/usr/bin/env python3
"""Create a detached Ed25519 envelope for Sovereign P23 evidence.

This utility belongs on the trusted infrastructure controller, not the
Sovereign daemon host. The private key must remain outside the deployment
fleet. The generated envelope contains public facts only.
"""
from __future__ import annotations

import argparse
import base64
import json
import os
import pathlib
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any

MAX_PAYLOAD_BYTES = 64 * 1024
KIND = "sovereign.policy.evidence.v1"


def fail(message: str) -> "NoReturn":
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(2)


def read_json(path: pathlib.Path) -> dict[str, Any]:
    try:
        metadata = path.lstat()
    except OSError as exc:
        fail(f"cannot stat payload: {exc}")
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode) or metadata.st_size > MAX_PAYLOAD_BYTES:
        fail("payload must be a regular non-symlink file no larger than 64 KiB")
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        fail(f"invalid payload JSON: {exc}")
    if not isinstance(payload, dict):
        fail("payload JSON must be an object")
    return payload


def validate_payload(payload: dict[str, Any], kind: str) -> None:
    now = int(time.time())
    common = {"schema_version", "kind", "app_id", "environment", "source", "issued_at_unix", "expires_at_unix"}
    specific = ({"resource_id", "encryption_at_rest", "algorithm", "key_reference_sha256"}
                if kind == "encryption" else
                {"period_start_unix", "period_end_unix", "observed_at_unix", "observed_egress_bytes", "egress_budget_bytes", "instance_type", "allowed_instance_types"})
    required = common | specific
    missing = sorted(required - payload.keys())
    extra = sorted(payload.keys() - required)
    if missing:
        fail(f"payload is missing required fields: {', '.join(missing)}")
    if extra:
        fail(f"payload contains unsupported fields: {', '.join(extra)}")
    if type(payload["schema_version"]) is not int or payload["schema_version"] != 1 or payload["kind"] != KIND:
        fail("schema_version must be integer 1 and kind must be sovereign.policy.evidence.v1")
    for name in ("app_id", "environment", "source"):
        value = payload[name]
        if not isinstance(value, str) or not value or len(value) > 128 or any(ord(c) < 32 for c in value):
            fail(f"{name} must be a non-empty, bounded string without control characters")
    if len(payload["app_id"]) > 64 or any(not (c.isascii() and (c.isalnum() or c in "-_")) for c in payload["app_id"]):
        fail("app_id must use only ASCII letters, digits, hyphen or underscore and be at most 64 characters")
    if payload["environment"] not in ("dev", "staging", "prod"):
        fail("environment must be dev, staging or prod")
    issued, expires = payload["issued_at_unix"], payload["expires_at_unix"]
    max_ttl = 86400 if kind == "encryption" else 900
    if isinstance(issued, bool) or isinstance(expires, bool) or not isinstance(issued, int) or not isinstance(expires, int) or issued > now + 30 or expires <= now or expires <= issued or expires - issued > max_ttl:
        fail(f"evidence must be currently valid and no longer than {max_ttl} seconds")
    if kind == "encryption":
        if not isinstance(payload["resource_id"], str) or not payload["resource_id"].strip() or len(payload["resource_id"]) > 256 or any(ord(c) < 32 for c in payload["resource_id"]):
            fail("resource_id must be a non-empty string of at most 256 characters")
        if not isinstance(payload["encryption_at_rest"], bool):
            fail("encryption_at_rest must be a boolean")
        if not isinstance(payload["algorithm"], str) or not payload["algorithm"] or len(payload["algorithm"]) > 128 or any(ord(c) < 32 for c in payload["algorithm"]):
            fail("algorithm must be a non-empty bounded string without control characters")
        digest = payload["key_reference_sha256"]
        if not isinstance(digest, str) or len(digest) != 64 or any(c not in "0123456789abcdefABCDEF" for c in digest):
            fail("key_reference_sha256 must be a SHA-256 hex digest")
    else:
        timestamps = ("period_start_unix", "period_end_unix", "observed_at_unix")
        if any(isinstance(payload[name], bool) or not isinstance(payload[name], int) for name in timestamps):
            fail("cost period timestamps must be integer Unix seconds")
        period_start = payload["period_start_unix"]
        period_end = payload["period_end_unix"]
        observed_at = payload["observed_at_unix"]
        if (period_start <= 0 or period_end <= period_start or period_end - period_start > 366 * 86400
                or observed_at < period_start or observed_at >= period_end
                or observed_at > now + 30 or now - observed_at > 900
                or issued < observed_at or issued - observed_at > 30
                or period_start > now or period_end <= now):
            fail("cost observation must be fresh and inside the active billing period (maximum 366 days)")
        for name in ("observed_egress_bytes", "egress_budget_bytes"):
            if not isinstance(payload[name], int) or isinstance(payload[name], bool) or payload[name] < 0 or payload[name] > 2**64 - 1:
                fail(f"{name} must be an unsigned 64-bit integer")
        if not isinstance(payload["instance_type"], str) or not payload["instance_type"] or len(payload["instance_type"]) > 128:
            fail("instance_type must be a non-empty bounded string")
        allowed = payload["allowed_instance_types"]
        if not isinstance(allowed, list) or not 1 <= len(allowed) <= 128 or any(not isinstance(x, str) or not x or len(x) > 128 or any(ord(c) < 32 for c in x) for x in allowed):
            fail("allowed_instance_types must contain 1–128 non-empty bounded strings")
        if len(set(allowed)) != len(allowed):
            fail("allowed_instance_types must not contain duplicates")


def read_private_key(path: pathlib.Path) -> None:
    try:
        info = path.lstat()
    except OSError as exc:
        fail(f"cannot stat private key: {exc}")
    if not path.is_absolute() or stat.S_ISLNK(info.st_mode) or not stat.S_ISREG(info.st_mode):
        fail("private key must be an absolute path to a regular non-symlink file")
    if hasattr(os, "getuid") and info.st_uid != os.getuid():
        fail("private key must be owned by the current user")
    if info.st_mode & 0o077:
        fail("private key permissions must be 0600 or stricter")


def openssl(args: list[str], *, input_bytes: bytes | None = None) -> bytes:
    try:
        result = subprocess.run(
            ["openssl", *args], input=input_bytes, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, check=False, timeout=10,
            env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        fail(f"OpenSSL operation failed: {exc}")
    if result.returncode != 0:
        fail("OpenSSL rejected the evidence signing operation")
    return result.stdout


def atomic_write_new(path: pathlib.Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temp_name = tempfile.mkstemp(prefix=".policy-evidence-", dir=path.parent)
    temp_path = pathlib.Path(temp_name)
    try:
        os.fchmod(fd, 0o640)
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        # A same-directory hard link atomically publishes the complete file
        # without replacing an existing envelope or following a target link.
        os.link(temp_path, path, follow_symlinks=False)
    except FileExistsError:
        fail("output already exists; refusing to overwrite signed evidence")
    except OSError as exc:
        fail(f"cannot atomically publish evidence output: {exc}")
    finally:
        try:
            temp_path.unlink(missing_ok=True)
        except OSError:
            pass
    try:
        directory_fd = os.open(path.parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    except OSError:
        # File content has already been fsynced; directory fsync is best effort
        # on filesystems that do not support opening directories.
        pass


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kind", choices=("encryption", "cost"), required=True)
    parser.add_argument("--payload", type=pathlib.Path, required=True)
    parser.add_argument("--private-key", type=pathlib.Path, required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--export-trust-key", type=pathlib.Path, help="write base64 raw Ed25519 public key (install out-of-band)")
    args = parser.parse_args()

    read_private_key(args.private_key)
    payload = read_json(args.payload)
    validate_payload(payload, args.kind)
    canonical = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    if len(canonical) > MAX_PAYLOAD_BYTES:
        fail("canonical payload exceeds 64 KiB")

    with tempfile.TemporaryDirectory(prefix="sovereign-policy-evidence-") as temp:
        input_path = pathlib.Path(temp) / "payload.json"
        input_path.write_bytes(canonical)
        signature = openssl(["pkeyutl", "-sign", "-rawin", "-inkey", str(args.private_key), "-in", str(input_path)])
        if len(signature) != 64:
            fail("OpenSSL returned an invalid Ed25519 signature length")
        envelope = {
            "payload_b64": base64.b64encode(canonical).decode("ascii"),
            "signature_b64": base64.b64encode(signature).decode("ascii"),
        }
        encoded = (json.dumps(envelope, sort_keys=True, separators=(",", ":")) + "\n").encode("ascii")
        atomic_write_new(args.output, encoded)
        if args.export_trust_key:
            der = openssl(["pkey", "-in", str(args.private_key), "-pubout", "-outform", "DER"])
            if len(der) < 32:
                fail("OpenSSL returned an invalid Ed25519 public key")
            raw_public = der[-32:]
            trust_text = (base64.b64encode(raw_public).decode("ascii") + "\n").encode("ascii")
            atomic_write_new(args.export_trust_key, trust_text)

    print(f"signed {args.kind} evidence: {args.output}")


if __name__ == "__main__":
    main()
