#!/usr/bin/env python3
"""Offline integration test for P23 Ed25519 evidence envelope creation."""
import base64
import json
import os
import pathlib
import subprocess
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/sign-policy-evidence.py"


def run(args, ok=True):
    result = subprocess.run(args, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if ok and result.returncode != 0:
        raise AssertionError(f"command failed: {args}\n{result.stdout}\n{result.stderr}")
    if not ok and result.returncode == 0:
        raise AssertionError(f"command unexpectedly succeeded: {args}")
    return result


def main():
    with tempfile.TemporaryDirectory(prefix="p23-evidence-test-") as temp:
        root = pathlib.Path(temp)
        private_key = root / "private.pem"
        public_key = root / "public.pem"
        payload_file = root / "payload.json"
        envelope_file = root / "evidence.json"
        trust_file = root / "trust.pub"
        run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(private_key)])
        os.chmod(private_key, 0o600)
        run(["openssl", "pkey", "-in", str(private_key), "-pubout", "-out", str(public_key)])
        now = int(time.time())
        payload = {
            "schema_version": 1, "kind": "sovereign.policy.evidence.v1",
            "app_id": "12345678-1234-1234-1234-123456789abc", "environment": "prod",
            "resource_id": "pg-primary", "encryption_at_rest": True,
            "algorithm": "AES-256-GCM", "key_reference_sha256": "a" * 64,
            "source": "test-kms-attestor", "issued_at_unix": now, "expires_at_unix": now + 3600,
        }
        payload_file.write_text(json.dumps(payload), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(envelope_file), "--export-trust-key", str(trust_file)])
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(envelope_file)], ok=False)
        envelope = json.loads(envelope_file.read_text())
        canonical = base64.b64decode(envelope["payload_b64"])
        signature = base64.b64decode(envelope["signature_b64"])
        signed_payload = root / "signed-payload.json"
        signature_file = root / "signature.bin"
        signed_payload.write_bytes(canonical)
        signature_file.write_bytes(signature)
        run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public_key), "-rawin",
             "-in", str(signed_payload), "-sigfile", str(signature_file)])
        trust = base64.b64decode(trust_file.read_text().strip())
        assert len(trust) == 32
        assert json.loads(canonical)["resource_id"] == "pg-primary"

        tampered = dict(payload, resource_id="pg-other")
        payload_file.write_text(json.dumps(tampered), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "tampered.json")])
        tampered_env = json.loads((root / "tampered.json").read_text())
        tampered_payload = root / "tampered-payload.json"
        tampered_sig = root / "tampered-signature.bin"
        tampered_payload.write_bytes(base64.b64decode(tampered_env["payload_b64"]))
        tampered_sig.write_bytes(base64.b64decode(tampered_env["signature_b64"]))
        # Validly signed changed context is expected; identity binding occurs in
        # the daemon verifier. A modified payload without a new signature fails.
        mutated = root / "mutated-payload.json"
        mutated.write_bytes(canonical.replace(b"pg-primary", b"pg-altered"))
        run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public_key), "-rawin",
             "-in", str(mutated), "-sigfile", str(signature_file)], ok=False)

        invalid = dict(payload, expires_at_unix=now + 999999)
        payload_file.write_text(json.dumps(invalid), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "invalid.json")], ok=False)

        # bool is an int subclass in Python; the signer must not accept true as schema version 1.
        invalid_schema = dict(payload, schema_version=True, expires_at_unix=now + 300)
        payload_file.write_text(json.dumps(invalid_schema), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "invalid-schema.json")], ok=False)

        invalid_algorithm = dict(payload, algorithm="AES-GCM\nforged", expires_at_unix=now + 300)
        payload_file.write_text(json.dumps(invalid_algorithm), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "invalid-algorithm.json")], ok=False)

        invalid_resource = dict(payload, resource_id="  ", expires_at_unix=now + 300)
        payload_file.write_text(json.dumps(invalid_resource), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "encryption", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "invalid-resource.json")], ok=False)

        cost_payload = {
            "schema_version": 1, "kind": "sovereign.policy.evidence.v1",
            "app_id": payload["app_id"], "environment": "prod",
            "period_start_unix": now - 3600, "period_end_unix": now + 3600, "observed_at_unix": now,
            "observed_egress_bytes": 1200, "egress_budget_bytes": 1000,
            "instance_type": "unapproved.large", "allowed_instance_types": ["approved.small"],
            "source": "test-cost-attestor", "issued_at_unix": now, "expires_at_unix": now + 600,
        }
        payload_file.write_text(json.dumps(cost_payload), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "cost", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "cost.json")])

        invalid_period = dict(cost_payload, observed_at_unix=now - 901, issued_at_unix=now - 900,
                              expires_at_unix=now + 300)
        payload_file.write_text(json.dumps(invalid_period), encoding="utf-8")
        run(["python3", str(SCRIPT), "--kind", "cost", "--payload", str(payload_file),
             "--private-key", str(private_key), "--output", str(root / "stale-cost.json")], ok=False)

    print("P23 evidence signer integration: 11/11 passed")


if __name__ == "__main__":
    main()
