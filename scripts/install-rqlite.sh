#!/usr/bin/env bash
# Install the P21-pinned rqlite release after SHA-256 verification.
set -euo pipefail

VERSION="10.7.4"
PREFIX="${PREFIX:-/usr/local/bin}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

OS="$(uname -s)"
ARCH="$(uname -m)"
if [[ "$OS" != "Linux" ]]; then
  echo "unsupported operating system: $OS (P21 node package is Linux-only)" >&2
  exit 2
fi

case "$ARCH" in
  x86_64|amd64)
    if command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
      ASSET="rqlite-v${VERSION}-linux-amd64-musl.tar.gz"
      SHA256="a009ba2e241bf1876fba7052971599294d8991142c28170669236e94de6e0a00"
    else
      ASSET="rqlite-v${VERSION}-linux-amd64.tar.gz"
      SHA256="e545dc12f6e161f04e80c3e382ea83e1c3bdb62ba071b875234007ff09361b14"
    fi
    ;;
  aarch64|arm64)
    ASSET="rqlite-v${VERSION}-linux-arm64.tar.gz"
    SHA256="c0b16850aad82c16c72e6453382503a2f6c3037a0ef2359ce0bc392e73f9509a"
    ;;
  *)
    echo "unsupported Linux architecture: $ARCH" >&2
    exit 2
    ;;
esac

URL="https://github.com/rqlite/rqlite/releases/download/v${VERSION}/${ASSET}"
ARCHIVE="$TMP_DIR/$ASSET"
curl --fail --location --proto '=https' --proto-redir '=https' --tlsv1.2 \
  --retry 3 --retry-all-errors --output "$ARCHIVE" "$URL"
printf '%s  %s\n' "$SHA256" "$ARCHIVE" | sha256sum --check --status || {
  echo "rqlite archive SHA-256 mismatch; refusing to install" >&2
  exit 1
}

# Refuse absolute or parent-traversal paths before extraction.
while IFS= read -r entry; do
  case "$entry" in
    /*|..|../*|*/../*|*/..) echo "unsafe archive path: $entry" >&2; exit 1 ;;
  esac
done < <(tar -tzf "$ARCHIVE")

mkdir -p "$TMP_DIR/unpacked" "$PREFIX"
tar --no-same-owner --no-same-permissions -xzf "$ARCHIVE" -C "$TMP_DIR/unpacked"
RQLITED="$(find "$TMP_DIR/unpacked" -type f -name rqlited -print -quit)"
RQLITE="$(find "$TMP_DIR/unpacked" -type f -name rqlite -print -quit)"
if [[ -z "$RQLITED" || -z "$RQLITE" ]]; then
  echo "verified archive did not contain both rqlited and rqlite binaries" >&2
  exit 1
fi

install -m 0755 "$RQLITED" "$PREFIX/rqlited"
install -m 0755 "$RQLITE" "$PREFIX/rqlite"
"$PREFIX/rqlited" -version
printf 'Installed rqlite %s into %s\n' "$VERSION" "$PREFIX"
