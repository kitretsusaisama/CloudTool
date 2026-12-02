#!/usr/bin/env bash
# Fetch the pinned upstream Caddy binary for an air-gapped Sovereign kit.
# Run only in a connected, controlled release builder; installed hosts never
# execute this script or fetch Caddy.
set -euo pipefail

readonly CADDY_VERSION="2.11.9"
# SHA-256 of the official Caddy release checksum file, published as the
# v2.11.9 GitHub release asset. This prevents trusting a checksum file fetched
# from the same network without an independent pin.
readonly CADDY_CHECKSUMS_SHA256="e4e1e43b78299733b19b8aeab8abebcf57aef4f5dae617be125016f9e4e0299f"

usage() {
  cat <<'USAGE'
Usage: scripts/fetch-caddy-airgap.sh --out FILE [--arch amd64|arm64]

Fetches the pinned official Caddy binary and verifies it against a pinned
release-checksum file and the asset's SHA-256 before publishing it.
USAGE
}

OUT=""
ARCH=""
while (($#)); do
  case "$1" in
    --out) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; OUT="$2"; shift 2 ;;
    --arch) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; ARCH="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done
[[ -n "$OUT" ]] || { usage >&2; exit 2; }
if [[ -z "$ARCH" ]]; then
  case "$(uname -m)" in
    x86_64) ARCH=amd64 ;;
    aarch64|arm64) ARCH=arm64 ;;
    *) echo "unsupported architecture: $(uname -m)" >&2; exit 2 ;;
  esac
fi
case "$ARCH" in amd64|arm64) ;; *) echo "unsupported Caddy architecture: $ARCH" >&2; exit 2 ;; esac

for tool in curl tar sha256sum awk grep install; do
  command -v "$tool" >/dev/null 2>&1 || { echo "missing required build tool: $tool" >&2; exit 1; }
done

asset="caddy_${CADDY_VERSION}_linux_${ARCH}.tar.gz"
base="https://github.com/caddyserver/caddy/releases/download/v${CADDY_VERSION}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl --fail --show-error --silent --location --proto '=https' --tlsv1.2 \
  "$base/caddy_${CADDY_VERSION}_checksums.txt" -o "$tmp/checksums.txt"
printf '%s  %s\n' "$CADDY_CHECKSUMS_SHA256" "$tmp/checksums.txt" | sha256sum --check --status \
  || { echo "official Caddy checksum-file digest mismatch" >&2; exit 1; }

expected="$(awk -v name="$asset" '$2 == name || $2 == "*" name {print $1; exit}' "$tmp/checksums.txt")"
[[ "$expected" =~ ^[0-9a-fA-F]{64}$ ]] || { echo "asset checksum missing from official checksum file: $asset" >&2; exit 1; }
curl --fail --show-error --silent --location --proto '=https' --tlsv1.2 \
  "$base/$asset" -o "$tmp/$asset"
printf '%s  %s\n' "$expected" "$tmp/$asset" | sha256sum --check --status \
  || { echo "Caddy asset checksum mismatch: $asset" >&2; exit 1; }

# Only extract the one expected regular file; reject archive paths outside the
# root and reject symlink/hardlink entries before extraction.
while IFS= read -r member; do
  case "$member" in
    caddy|caddy/|LICENSE|LICENSE/|README.md|README.md/) ;;
    *) echo "unexpected path in Caddy release archive: $member" >&2; exit 1 ;;
  esac
done < <(tar -tzf "$tmp/$asset")
mkdir "$tmp/unpacked"
tar --no-same-owner --no-same-permissions -xzf "$tmp/$asset" -C "$tmp/unpacked" caddy
[[ -f "$tmp/unpacked/caddy" && ! -L "$tmp/unpacked/caddy" ]] || { echo "Caddy archive did not contain a regular binary" >&2; exit 1; }
chmod 0755 "$tmp/unpacked/caddy"
version_output="$("$tmp/unpacked/caddy" version 2>&1)"
[[ "$version_output" == *"${CADDY_VERSION}"* ]] || { echo "unexpected Caddy version: $version_output" >&2; exit 1; }
mkdir -p "$(dirname "$OUT")"
install -m 0755 "$tmp/unpacked/caddy" "$OUT"
echo "verified Caddy ${CADDY_VERSION} (${ARCH}) -> $OUT"
