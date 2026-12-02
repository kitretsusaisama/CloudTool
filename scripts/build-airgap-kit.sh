#!/usr/bin/env bash
# Build a signed, network-independent Sovereign air-gap distribution.
# This runs on a connected release builder. The resulting installer performs
# no network requests and verifies every artifact using an out-of-band key.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION=""
ARCH=""
SOVEREIGN_BIN=""
CADDY_BIN=""
SIGNING_KEY=""
PUBLIC_KEY=""
OUT_DIR=""
SKIP_DEB=0
IMAGES=()

usage() {
  cat <<'USAGE'
Usage:
  scripts/build-airgap-kit.sh \
    --version VERSION --arch amd64|arm64 \
    --sovereign-bin FILE --caddy-bin FILE \
    --signing-key ED25519_PRIVATE.pem --public-key ED25519_PUBLIC.pem \
    --out DIR [--skip-deb]

Builds:
  sovereign-airgap-VERSION-ARCH.tar.gz  Signed payload distribution
  sovereign_VERSION_ARCH.deb            Debian package (unless --skip-deb)
  bundle.meta                           Release metadata
  SHA256SUMS.release[.sig]              Ed25519-signed release checksums
  install-offline.sh[.sig]              Ed25519-signed offline installer

The public key is copied to the bundle for convenience only. Operators MUST
verify it against a separately trusted fingerprint before using it.
USAGE
}
die() { echo "ERROR: $*" >&2; exit 1; }

while (($#)); do
  case "$1" in
    --version) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; VERSION="$2"; shift 2 ;;
    --arch) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; ARCH="$2"; shift 2 ;;
    --sovereign-bin) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; SOVEREIGN_BIN="$2"; shift 2 ;;
    --caddy-bin) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; CADDY_BIN="$2"; shift 2 ;;
    --signing-key) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; SIGNING_KEY="$2"; shift 2 ;;
    --public-key) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; PUBLIC_KEY="$2"; shift 2 ;;
    --out) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; OUT_DIR="$2"; shift 2 ;;
    --skip-deb) SKIP_DEB=1; shift ;;
    --image) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; IMAGES+=("$2"); shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done

[[ "$VERSION" =~ ^[0-9][A-Za-z0-9.+~-]*$ ]] || die "invalid version"
case "$ARCH" in amd64|arm64) ;; *) die "--arch must be amd64 or arm64" ;; esac
for f in "$SOVEREIGN_BIN" "$CADDY_BIN" "$SIGNING_KEY" "$PUBLIC_KEY"; do
  [[ -n "$f" && -f "$f" && ! -L "$f" ]] || die "required regular file missing or symlink: $f"
done
[[ -n "$OUT_DIR" ]] || die "--out is required"
for tool in openssl sha256sum tar install file readelf stat cmp awk find sort xargs; do
  command -v "$tool" >/dev/null 2>&1 || die "missing build tool: $tool"
done
[[ "$(openssl pkey -in "$SIGNING_KEY" -text -noout 2>/dev/null | head -1)" == *"ED25519"* ]] || die "signing key must be Ed25519"
[[ "$(openssl pkey -pubin -in "$PUBLIC_KEY" -text -noout 2>/dev/null | head -1)" == *"ED25519"* ]] || die "public key must be Ed25519"
key_mode="$(stat -c '%a' "$SIGNING_KEY")"
(( (8#$key_mode & 077) == 0 )) || die "signing key permissions are too broad (require 0600 or stricter)"

# Reject a signing-key/public-key mismatch before emitting artifacts.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
openssl pkey -in "$SIGNING_KEY" -pubout -outform DER -out "$tmp/derived-public.der" 2>/dev/null
openssl pkey -pubin -in "$PUBLIC_KEY" -outform DER -out "$tmp/supplied-public.der" 2>/dev/null
cmp -s "$tmp/derived-public.der" "$tmp/supplied-public.der" || die "public key does not match signing key"

expected_machine=""
case "$ARCH" in amd64) expected_machine='Advanced Micro Devices X86-64' ;; arm64) expected_machine='AArch64' ;; esac
for bin in "$SOVEREIGN_BIN" "$CADDY_BIN"; do
  desc="$(file -b "$bin")"
  [[ "$desc" == *ELF* ]] || die "not an ELF executable: $bin ($desc)"
  machine="$(readelf -h "$bin" | awk -F: '/Machine:/ {gsub(/^[[:space:]]+/, "", $2); print $2; exit}')"
  [[ "$machine" == "$expected_machine" ]] || die "binary architecture mismatch for $bin (expected $ARCH/$expected_machine; got $machine; $desc)"
done
for image in "${IMAGES[@]}"; do
  [[ -f "$image" && ! -L "$image" ]] || die "image archive missing or symlink: $image"
  [[ "$(file -b "$image")" == *"tar archive"* || "$(file -b "$image")" == *"gzip compressed data"* ]] || die "image must be a Docker/OCI tar archive: $image"
done

sov_version_output="$("$SOVEREIGN_BIN" --version 2>&1 || true)"
[[ "$sov_version_output" == *"$VERSION"* ]] || die "Sovereign binary version does not contain requested version $VERSION: $sov_version_output"
caddy_version_output="$("$CADDY_BIN" version 2>&1 || true)"
[[ "$caddy_version_output" == *"2.11.9"* ]] || die "Caddy must be pinned to 2.11.9: $caddy_version_output"

OUT_DIR="$(mkdir -p "$OUT_DIR" && cd "$OUT_DIR" && pwd)"
work="$tmp/work"
rootfs="$work/rootfs"
mkdir -p \
  "$rootfs/usr/bin" \
  "$rootfs/usr/lib/sovereign/bin" \
  "$rootfs/usr/lib/systemd/system" \
  "$rootfs/etc/sovereign" \
  "$rootfs/usr/share/doc/sovereign" \
  "$rootfs/usr/share/sovereign" \
  "$rootfs/usr/share/sovereign/images"

install -m 0755 "$SOVEREIGN_BIN" "$rootfs/usr/bin/sovereign"
install -m 0755 "$CADDY_BIN" "$rootfs/usr/lib/sovereign/bin/caddy"
install -m 0644 "$ROOT/deploy/airgap/sovereign.service" "$rootfs/usr/lib/systemd/system/sovereign.service"
install -m 0644 "$ROOT/deploy/airgap/sovereign-caddy.service" "$rootfs/usr/lib/systemd/system/sovereign-caddy.service"
install -m 0644 "$ROOT/deploy/airgap/sovereign.toml" "$rootfs/etc/sovereign/sovereign.toml"
install -m 0644 "$ROOT/crates/sovereign/src/scripts/Caddyfile" "$rootfs/etc/sovereign/Caddyfile"
install -m 0644 "$ROOT/docs/air-gapped-install.md" "$rootfs/usr/share/doc/sovereign/air-gapped-install.md"
install -m 0644 "$ROOT/CHANGELOG.md" "$rootfs/usr/share/doc/sovereign/CHANGELOG.md"
cp -a "$ROOT/docs" "$rootfs/usr/share/doc/sovereign/docs"
install -m 0644 "$ROOT/deploy/airgap/sovereign.spec" "$rootfs/usr/share/sovereign/sovereign.spec"
image_index=0
for image in "${IMAGES[@]}"; do
  image_index=$((image_index + 1))
  printf -v image_name 'image-%03d.tar' "$image_index"
  install -m 0644 "$image" "$rootfs/usr/share/sovereign/images/$image_name"
done

# Inner manifest protects the expanded tree independently of the outer
# release manifest and makes post-copy verification possible.
(
  cd "$rootfs"
  find usr etc -type f ! -path usr/share/sovereign/SHA256SUMS.payload -print0 | sort -z | xargs -0 sha256sum > usr/share/sovereign/SHA256SUMS.payload
)

payload_name="sovereign-airgap-${VERSION}-${ARCH}.tar.gz"
(
  cd "$rootfs"
  tar --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner \
      --format=posix --pax-option=delete=atime,delete=ctime -czf "$work/$payload_name" .
)

# Reproducible Debian package, with no online package dependencies. Docker is
# deliberately optional: local image archives can be loaded separately.
if (( SKIP_DEB == 0 )); then
  command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb unavailable; use --skip-deb"
  pkgroot="$work/deb-root"
  mkdir -p "$pkgroot/DEBIAN"
  cp -a "$rootfs/." "$pkgroot/"
  cat > "$pkgroot/DEBIAN/control" <<CONTROL
Package: sovereign-runtime
Version: $VERSION
Section: admin
Priority: optional
Architecture: $ARCH
Maintainer: Sovereign Runtime <release@sovereignruntime.dev>
Depends: systemd, passwd, util-linux, coreutils, grep, mawk, openssl, tar
Description: Sovereign application runtime with bundled offline Caddy proxy
 Offline install package. Does not require Docker; configure an OCI runtime
 separately when deploying containerized applications.
CONTROL
  cat > "$pkgroot/DEBIAN/conffiles" <<'CONFFILES'
/etc/sovereign/sovereign.toml
/etc/sovereign/Caddyfile
CONFFILES
  cat > "$pkgroot/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -eu
if ! getent group sovereign >/dev/null 2>&1; then
  groupadd --system sovereign
fi
if ! id sovereign >/dev/null 2>&1; then
  useradd --system --gid sovereign --home-dir /var/lib/sovereign \
    --create-home --shell /usr/sbin/nologin sovereign
fi
install -d -o sovereign -g sovereign -m 0750 \
  /var/lib/sovereign /var/lib/sovereign-caddy \
  /var/log/sovereign /var/log/sovereign-caddy
chgrp sovereign /etc/sovereign
chmod 0750 /etc/sovereign
if command -v runuser >/dev/null 2>&1; then
  for config in /etc/sovereign/sovereign.toml /etc/sovereign/Caddyfile; do
    runuser -u sovereign -- test -r "$config" || { echo "ERROR: sovereign cannot read $config" >&2; exit 1; }
  done
  runuser -u sovereign -- env \
    HOME=/var/lib/sovereign-caddy \
    XDG_DATA_HOME=/var/lib/sovereign-caddy/.local/share \
    /usr/lib/sovereign/bin/caddy validate --config /etc/sovereign/Caddyfile
fi
if command -v systemd-analyze >/dev/null 2>&1; then
  systemd-analyze verify /usr/lib/systemd/system/sovereign-caddy.service /usr/lib/systemd/system/sovereign.service
fi
if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload >/dev/null 2>&1 || true
fi
# Services are intentionally not enabled or started automatically.
exit 0
POSTINST
  cat > "$pkgroot/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -eu
if command -v systemctl >/dev/null 2>&1; then
  systemctl stop sovereign.service sovereign-caddy.service >/dev/null 2>&1 || true
fi
exit 0
PRERM
  cat > "$pkgroot/DEBIAN/postrm" <<'POSTRM'
#!/bin/sh
set -eu
if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload >/dev/null 2>&1 || true
fi
# User data and Caddy PKI are never removed by package removal.
exit 0
POSTRM
  chmod 0755 "$pkgroot/DEBIAN/postinst" "$pkgroot/DEBIAN/prerm" "$pkgroot/DEBIAN/postrm"
  dpkg-deb --root-owner-group --build "$pkgroot" "$work/sovereign_${VERSION}_${ARCH}.deb" >/dev/null
fi

# Metadata uses a simple key/value format so an air-gapped host does not need
# Python or jq merely to identify the bundle.
cat > "$work/bundle.meta" <<META
format=sovereign-airgap-v1
version=$VERSION
architecture=$ARCH
caddy_version=2.11.9
payload=$payload_name
package=sovereign_${VERSION}_${ARCH}.deb
image_count=${#IMAGES[@]}
public_key_fingerprint=$(sha256sum "$tmp/supplied-public.der" | awk '{print $1}')
META

# Copy the public key for operator convenience. Its trust must be established
# through an independently distributed fingerprint or key ceremony.
install -m 0644 "$PUBLIC_KEY" "$work/sovereign-release-public.pem"

# Installer will be added after this script; it is checked in and signed as a
# release input. Do not generate the installer from untrusted bundle content.
installer="$ROOT/scripts/install-airgap-kit.sh"
[[ -f "$installer" && ! -L "$installer" ]] || die "missing offline installer: $installer"
install -m 0755 "$installer" "$work/install-offline.sh"

# Produce an inner checksum file for the extracted tree (already done above),
# plus a signed outer inventory covering every distributable artifact.
install -m 0644 "$ROOT/docs/air-gapped-install.md" "$work/README.airgap.md"
files=("$payload_name" "bundle.meta" "install-offline.sh" "README.airgap.md" "sovereign-release-public.pem")
if (( SKIP_DEB == 0 )); then files+=("sovereign_${VERSION}_${ARCH}.deb"); fi
(
  cd "$work"
  for f in "${files[@]}"; do sha256sum "$f"; done | LC_ALL=C sort -k2 > SHA256SUMS.release
)
openssl pkeyutl -sign -rawin -inkey "$SIGNING_KEY" \
  -in "$work/SHA256SUMS.release" -out "$work/SHA256SUMS.release.sig"
openssl pkeyutl -sign -rawin -inkey "$SIGNING_KEY" \
  -in "$work/install-offline.sh" -out "$work/install-offline.sh.sig"

# Build into a temporary location and publish by directory rename to avoid a
# partially written kit appearing as a release.
final="$OUT_DIR/sovereign-airgap-${VERSION}-${ARCH}"
[[ ! -e "$final" ]] || die "output already exists: $final"
stage="$OUT_DIR/.sovereign-airgap-${VERSION}-${ARCH}.tmp.$$"
rm -rf "$stage"
mkdir -m 0755 "$stage"
cp -a "$work/." "$stage/"
# Verify release signature and every published artifact before publication.
openssl pkeyutl -verify -pubin -inkey "$PUBLIC_KEY" -rawin \
  -in "$stage/SHA256SUMS.release" -sigfile "$stage/SHA256SUMS.release.sig" >/dev/null
(cd "$stage" && sha256sum -c SHA256SUMS.release)
mv "$stage" "$final"
echo "Created signed Sovereign air-gap kit: $final"
