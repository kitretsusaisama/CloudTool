#!/usr/bin/env python3
"""Strict P21 G6 evidence gate. Templates/not_run statuses never pass."""
from __future__ import annotations
import argparse
import hashlib
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

REQUIRED = {
    "leader_loss_before_ack", "leader_loss_after_ack", "follower_loss",
    "two_voter_loss", "partition_2_1", "node_rejoin_catchup",
    "crash_after_job_claim", "crash_after_external_effect", "stale_worker_fencing",
    "cert_rotation", "invalid_certificate_rejected", "address_change_refusal",
    "membership_without_quorum_refusal", "backup_restore_integrity",
    "stale_epoch_rejected", "schema_mismatch_rejected", "mixed_load_72h",
}
SHA = re.compile(r"^[a-f0-9]{64}$")


def parse_time(value: object, name: str) -> datetime:
    if not isinstance(value, str):
        raise ValueError(f"{name} must be an ISO-8601 timestamp")
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if parsed.tzinfo is None or parsed.utcoffset() != timezone.utc.utcoffset(parsed):
        raise ValueError(f"{name} must be UTC with an explicit Z/+00:00 offset")
    return parsed


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("evidence", type=Path)
    args = parser.parse_args()
    try:
        evidence_meta = args.evidence.lstat()
        if args.evidence.is_symlink() or not args.evidence.is_file() or evidence_meta.st_size > 4 * 1024 * 1024:
            raise ValueError("evidence input must be a regular non-symlink file no larger than 4 MiB")
        evidence_path = args.evidence.resolve(strict=True)
        data = json.loads(evidence_path.read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001
        print(f"P21 G6 evidence: FAIL (cannot safely read evidence: {exc})")
        return 2
    errors: list[str] = []
    if not isinstance(data, dict):
        print("P21 G6 evidence: FAIL (top-level evidence must be a JSON object)")
        return 2
    if data.get("schema") != "sovereign-p21-qualification/1":
        errors.append("unsupported evidence schema")
    run = data.get("run", {})
    if run.get("rqlite_version") != "10.7.4":
        errors.append("rqlite version must be exactly 10.7.4")
    try:
        started = parse_time(run.get("started_at_utc"), "run.started_at_utc")
        completed = parse_time(run.get("completed_at_utc"), "run.completed_at_utc")
        if completed <= started:
            errors.append("run completed_at_utc must be after started_at_utc")
    except Exception as exc:  # noqa: BLE001
        errors.append(str(exc))

    environment = data.get("environment", {})
    nodes = environment.get("nodes", []) if isinstance(environment, dict) else []
    if not isinstance(nodes, list):
        nodes = []
        errors.append("environment.nodes must be an array")
    if environment.get("live_cluster") is not True or environment.get("node_count") != 3 or len(nodes) != 3:
        errors.append("evidence must describe a live three-node qualification cluster")
    if any(not isinstance(node, dict) for node in nodes):
        errors.append("each node record must be an object")
        nodes = [node for node in nodes if isinstance(node, dict)]
    if len({node.get("node_id") for node in nodes}) != 3:
        errors.append("node IDs must be unique")
    if len({node.get("failure_domain") for node in nodes}) != 3:
        errors.append("three independent failure domains are required")
    if len({node.get("host_fingerprint") for node in nodes}) != 3:
        errors.append("host fingerprints must prove three distinct hosts")
    if environment.get("p20_g5_closed") is not True or environment.get("p11_g3_closed") is not True:
        errors.append("upstream P20 G5 and P11 G3 gates must both be closed")

    scenarios = data.get("scenarios", [])
    if not isinstance(scenarios, list):
        errors.append("scenarios must be an array")
        scenarios = []
    by_id: dict[str, dict] = {}
    for scenario in scenarios:
        if not isinstance(scenario, dict):
            errors.append("each scenario must be an object")
            continue
        ident = scenario.get("id")
        if not isinstance(ident, str) or ident in by_id:
            errors.append(f"scenario ID missing or duplicated: {ident!r}")
            continue
        by_id[ident] = scenario
        if scenario.get("status") != "passed":
            errors.append(f"scenario {ident} is {scenario.get('status')!r}, not passed")
        try:
            s = parse_time(scenario.get("started_at_utc"), f"{ident}.started_at_utc")
            e = parse_time(scenario.get("completed_at_utc"), f"{ident}.completed_at_utc")
            if e < s:
                errors.append(f"scenario {ident} completed before it started")
        except Exception as exc:  # noqa: BLE001
            errors.append(str(exc))
        artifacts = scenario.get("artifacts", [])
        if not isinstance(artifacts, list) or not artifacts:
            errors.append(f"scenario {ident} has no attached evidence artifacts")
            artifacts = []
        for artifact in artifacts:
            if not isinstance(artifact, dict):
                errors.append(f"scenario {ident} artifact record must be an object")
                continue
            rel = artifact.get("path", "")
            digest = artifact.get("sha256", "")
            if not isinstance(rel, str) or not rel or Path(rel).is_absolute() or ".." in Path(rel).parts:
                errors.append(f"scenario {ident} has an unsafe artifact path")
                continue
            if not isinstance(digest, str) or not SHA.fullmatch(digest):
                errors.append(f"scenario {ident} artifact has invalid SHA-256")
                continue
            artifact_path = evidence_path.parent / rel
            try:
                cursor = evidence_path.parent.resolve(strict=True)
                for component in Path(rel).parts:
                    cursor = cursor / component
                    part_meta = cursor.lstat()
                    if cursor.is_symlink():
                        raise ValueError("symlink component is not allowed")
                if not cursor.is_file() or part_meta.st_size > 256 * 1024 * 1024:
                    raise ValueError("artifact must be a regular file no larger than 256 MiB")
                hasher = hashlib.sha256()
                with cursor.open("rb") as artifact_file:
                    for chunk in iter(lambda: artifact_file.read(1024 * 1024), b""):
                        hasher.update(chunk)
                if hasher.hexdigest() != digest:
                    raise ValueError("SHA-256 mismatch")
            except Exception as exc:  # noqa: BLE001
                errors.append(f"scenario {ident} artifact {rel!r}: {exc}")
    missing = REQUIRED - set(by_id)
    extra = set(by_id) - REQUIRED
    if missing:
        errors.append("missing scenarios: " + ", ".join(sorted(missing)))
    if extra:
        errors.append("unexpected scenarios: " + ", ".join(sorted(extra)))
    reviewers = data.get("reviewers", [])
    if not isinstance(reviewers, list) or any(not isinstance(reviewer, str) for reviewer in reviewers):
        errors.append("reviewers must be an array of reviewer identifiers")
        reviewers = []
    if len(set(reviewers)) < 2:
        errors.append("at least two distinct reviewers are required")
    signoff = data.get("signoff", {})
    if not isinstance(signoff, dict):
        errors.append("signoff must be an object")
        signoff = {}
    if signoff.get("approved") is not True or not signoff.get("approver"):
        errors.append("G6 signoff is not approved")
    try:
        approved_at = parse_time(signoff.get("approved_at_utc"), "signoff.approved_at_utc")
        if 'completed' in locals() and approved_at < completed:
            errors.append("G6 approval predates completion of the evidence run")
    except Exception as exc:  # noqa: BLE001
        errors.append(str(exc))

    if errors:
        print(f"P21 G6 evidence: FAIL ({len(errors)} issues)")
        for error in errors:
            print(f"- {error}")
        return 2
    print("P21 G6 evidence: PASS — all required live scenarios and sign-offs are present")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
