#!/usr/bin/env bash
# Real Cosign OCI registry + native blob verification using ephemeral keys.
set -euo pipefail

command -v docker >/dev/null || { echo "docker is required" >&2; exit 2; }
command -v cosign >/dev/null || { echo "cosign is required" >&2; exit 2; }
command -v openssl >/dev/null || { echo "openssl is required" >&2; exit 2; }

root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
registry="sovereign-p23-registry-$$"
cleanup() {
  docker rm -f "$registry" >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT

export COSIGN_PASSWORD=""
docker run --detach --rm --name "$registry" -p 127.0.0.1:5000:5000 registry:2 >/dev/null
for _ in $(seq 1 60); do
  if curl --silent --fail http://127.0.0.1:5000/v2/ >/dev/null; then break; fi
  sleep 1
done
curl --silent --fail http://127.0.0.1:5000/v2/ >/dev/null

docker build --platform linux/amd64 --tag 127.0.0.1:5000/sovereign/p23-policy-test:ci "$root/tests/p23/oci-fixture"
docker push 127.0.0.1:5000/sovereign/p23-policy-test:ci
image_ref="$(docker image inspect 127.0.0.1:5000/sovereign/p23-policy-test:ci --format '{{index .RepoDigests 0}}')"
[[ "$image_ref" =~ @sha256:[0-9a-f]{64}$ ]] || { echo "registry did not return an immutable digest" >&2; exit 1; }

cosign generate-key-pair --output-key-prefix "$tmp/cosign"
cosign sign --yes --key "$tmp/cosign.key" --allow-insecure-registry "$image_ref"
cosign verify --key "$tmp/cosign.pub" --allow-insecure-registry "$image_ref" > "$tmp/oci-verified.json"
python3 - "$tmp/oci-verified.json" <<'PY'
import json, sys
value = json.load(open(sys.argv[1], encoding="utf-8"))
assert value, "Cosign returned no verified image signatures"
PY

printf 'native artifact fixture\n' > "$tmp/native.sov"
cosign sign-blob --yes --key "$tmp/cosign.key" --tlog-upload=false --output-signature "$tmp/native.sov.sig" "$tmp/native.sov"
cat "$tmp/native.sov" | cosign verify-blob --key "$tmp/cosign.pub" --signature "$tmp/native.sov.sig" -
printf 'tampered\n' >> "$tmp/native.sov"
if cat "$tmp/native.sov" | cosign verify-blob --key "$tmp/cosign.pub" --signature "$tmp/native.sov.sig" - >/dev/null 2>&1; then
  echo "Cosign accepted a tampered native artifact" >&2
  exit 1
fi

echo "P23 Cosign OCI + native blob integration: passed"
