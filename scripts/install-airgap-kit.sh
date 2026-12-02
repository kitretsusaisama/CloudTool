#!/usr/bin/env bash
# Offline installer for a signed Sovereign air-gap kit. No curl/wget or other
# network client is invoked. Verify this script's detached signature with an
# out-of-band trusted public key BEFORE executing it.
set -euo pipefail

SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PUBLIC_KEY=""
DESTDIR=""
ENABLE=0
START=0
LOAD_IMAGES=0

usage() {
  cat <<'USAGE'
Usage:
  # First verify this file before running it:
  openssl pkeyutl -verify -pubin -inkey TRUSTED_RELEASE_PUBLIC.pem \
    -rawin -in install-offline.sh -sigfile install-offline.sh.sig

  # Then install the verified bundle (no network access):
  sudo bash install-offline.sh --public-key TRUSTED_RELEASE_PUBLIC.pem

Options:
  --public-key FILE   Out-of-band trusted Ed25519 public key (required)
  --destdir DIR       Install under DIR for staging/tests; no root/systemd needed
  --enable-services   Enable Sovereign and bundled Caddy systemd units
  --start-services    Also start both services (requires --enable-services)
  --load-images       Load included OCI/Docker archives into Docker or Podman
  -h, --help          Show help
USAGE
}
die() { echo "ERROR: $*" >&2; exit 1; }
meta_value() {
  local key="$1"
  awk -F= -v k="$key" '$1 == k { sub(/^[^=]*=/, ""); print; count++ } END { if (count != 1) exit 1 }' "$SELF_DIR/bundle.meta"
}

while (($#)); do
  case "$1" in
    --public-key) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; PUBLIC_KEY="$2"; shift 2 ;;
    --destdir) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; DESTDIR="$2"; shift 2 ;;
    --enable-services) ENABLE=1; shift ;;
    --start-services) START=1; shift ;;
    --load-images) LOAD_IMAGES=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done
[[ -n "$PUBLIC_KEY" && -f "$PUBLIC_KEY" && ! -L "$PUBLIC_KEY" ]] || die "--public-key must name a trusted regular public-key file"
[[ "$(openssl pkey -pubin -in "$PUBLIC_KEY" -text -noout 2>/dev/null | head -1)" == *"ED25519"* ]] || die "trusted public key must be Ed25519"
(( START == 0 || ENABLE == 1 )) || die "--start-services requires --enable-services"
for tool in openssl sha256sum tar awk grep install; do
  command -v "$tool" >/dev/null 2>&1 || die "missing required offline install tool: $tool"
done
[[ -f "$SELF_DIR/SHA256SUMS.release" && -f "$SELF_DIR/SHA256SUMS.release.sig" ]] || die "release checksum manifest/signature missing"
[[ -f "$SELF_DIR/bundle.meta" && -f "$SELF_DIR/SHA256SUMS.release" ]] || die "bundle metadata missing"

# Verify the signed inventory before trusting any archive metadata or payload.
openssl pkeyutl -verify -pubin -inkey "$PUBLIC_KEY" -rawin \
  -in "$SELF_DIR/SHA256SUMS.release" -sigfile "$SELF_DIR/SHA256SUMS.release.sig" >/dev/null \
  || die "release manifest signature invalid; wrong key or tampered bundle"
expected_key_fingerprint="$(meta_value public_key_fingerprint 2>/dev/null || true)"
actual_key_fingerprint="$(openssl pkey -pubin -in "$PUBLIC_KEY" -outform DER | sha256sum | awk '{print $1}')"
[[ "$expected_key_fingerprint" =~ ^[0-9a-f]{64}$ && "$actual_key_fingerprint" == "$expected_key_fingerprint" ]] || \
  die "trusted public key fingerprint does not match signed bundle metadata"
(
  cd "$SELF_DIR"
  sha256sum -c SHA256SUMS.release
) || die "one or more release artifacts failed SHA-256 verification"

[[ "$(meta_value format)" == "sovereign-airgap-v1" ]] || die "unsupported bundle format"
version="$(meta_value version)"
arch="$(meta_value architecture)"
case "$arch" in amd64|arm64) ;; *) die "unsupported bundle architecture: $arch" ;; esac
payload_name="$(meta_value payload)"
[[ "$version" =~ ^[0-9][A-Za-z0-9.+~-]*$ ]] || die "invalid bundle version"
[[ "$payload_name" == "sovereign-airgap-${version}-${arch}.tar.gz" ]] || die "payload name does not match bundle metadata"
case "$(uname -m)" in
  x86_64) host_arch=amd64 ;;
  aarch64|arm64) host_arch=arm64 ;;
  *) die "unsupported host architecture: $(uname -m)" ;;
esac
[[ "$arch" == "$host_arch" ]] || die "bundle architecture $arch does not match host $host_arch"

payload="$SELF_DIR/$payload_name"
[[ -f "$payload" && ! -L "$payload" ]] || die "payload archive missing or symlink"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/rootfs"

# Reject absolute paths, traversal, and non-regular/non-directory archive
# members before extraction. The package is signed, but defense-in-depth here
# keeps a compromised build from writing outside the staging root.
while IFS= read -r member; do
  [[ -n "$member" ]] || continue
  [[ "$member" != /* ]] || die "absolute archive path rejected: $member"
  case "/$member/" in */../*|*/./../*) die "archive traversal rejected: $member" ;; esac
done < <(tar -tzf "$payload")
while IFS= read -r listing; do
  type="${listing:0:1}"
  [[ "$type" == "-" || "$type" == "d" ]] || die "archive contains a special file: $listing"
done < <(tar -tvzf "$payload")
tar --no-same-owner --no-same-permissions -xzf "$payload" -C "$tmp/rootfs"
[[ -f "$tmp/rootfs/usr/share/sovereign/SHA256SUMS.payload" ]] || die "payload inner manifest missing"
(
  cd "$tmp/rootfs"
  sha256sum -c usr/share/sovereign/SHA256SUMS.payload
) || die "payload content verification failed"

if [[ -n "$DESTDIR" ]]; then
  (( LOAD_IMAGES == 0 && ENABLE == 0 && START == 0 )) || die "--destdir cannot enable services or load images"
  mkdir -p "$DESTDIR"
  cp -a "$tmp/rootfs/." "$DESTDIR/"
  echo "Verified Sovereign $version ($arch) staged under $DESTDIR"
  exit 0
fi
[[ "$(id -u)" -eq 0 ]] || die "system install requires root; use sudo or --destdir for staging"
[[ -d /run/systemd/system ]] || die "systemd is not running; use package extraction or --destdir"
command -v systemctl >/dev/null 2>&1 || die "systemctl unavailable"
command -v systemd-analyze >/dev/null 2>&1 || die "systemd-analyze required to validate unit files"
for tool in getent groupadd useradd runuser; do command -v "$tool" >/dev/null 2>&1 || die "missing system account tool: $tool"; done

# Create a dedicated account but do not modify existing identities.
if ! getent group sovereign >/dev/null 2>&1; then groupadd --system sovereign; fi
if ! id sovereign >/dev/null 2>&1; then
  useradd --system --gid sovereign --home-dir /var/lib/sovereign \
    --create-home --shell /usr/sbin/nologin sovereign
fi

install -d -o sovereign -g sovereign -m 0750 \
  /var/lib/sovereign /var/lib/sovereign-caddy \
  /var/log/sovereign /var/log/sovereign-caddy
install -d -m 0755 /usr/bin /usr/lib/sovereign/bin \
  /usr/lib/systemd/system /usr/share/doc/sovereign /usr/share/sovereign
install -m 0755 "$tmp/rootfs/usr/bin/sovereign" /usr/bin/sovereign
install -m 0755 "$tmp/rootfs/usr/lib/sovereign/bin/caddy" /usr/lib/sovereign/bin/caddy
install -m 0644 "$tmp/rootfs/usr/lib/systemd/system/sovereign.service" /usr/lib/systemd/system/sovereign.service
install -m 0644 "$tmp/rootfs/usr/lib/systemd/system/sovereign-caddy.service" /usr/lib/systemd/system/sovereign-caddy.service

# Preserve operator-owned configuration. New defaults are emitted as .dist;
# overwriting TLS, listener, or private-network policy is never implicit.
install -d -o root -g sovereign -m 0750 /etc/sovereign
for config in sovereign.toml Caddyfile; do
  if [[ -e "/etc/sovereign/$config" ]]; then
    install -o root -g sovereign -m 0640 "$tmp/rootfs/etc/sovereign/$config" "/etc/sovereign/$config.dist"
    echo "Preserved /etc/sovereign/$config; new default written to .dist"
  else
    install -o root -g sovereign -m 0640 "$tmp/rootfs/etc/sovereign/$config" "/etc/sovereign/$config"
  fi
done
for config in /etc/sovereign/sovereign.toml /etc/sovereign/Caddyfile; do
  runuser -u sovereign -- test -r "$config" || die "service account sovereign cannot read $config; grant group read access without broadening secret permissions"
done
# Validate the actual installed Caddyfile as the service identity before
# systemd sees the units. ExecStartPre repeats this validation at every start.
runuser -u sovereign -- env \
  HOME=/var/lib/sovereign-caddy \
  XDG_DATA_HOME=/var/lib/sovereign-caddy/.local/share \
  /usr/lib/sovereign/bin/caddy validate --config /etc/sovereign/Caddyfile \
  || die "bundled Caddy rejected /etc/sovereign/Caddyfile"
# Verify after installation so systemd can resolve the ExecStart binaries.
# Failure aborts before daemon-reload, enable, or start; remove/repair the
# installed files manually if the target system rejects the unit policy.
systemd-analyze verify /usr/lib/systemd/system/sovereign-caddy.service /usr/lib/systemd/system/sovereign.service \
  || die "installed systemd units failed systemd-analyze verify"
install -m 0644 "$tmp/rootfs/usr/share/doc/sovereign/air-gapped-install.md" /usr/share/doc/sovereign/air-gapped-install.md
install -m 0644 "$tmp/rootfs/usr/share/doc/sovereign/CHANGELOG.md" /usr/share/doc/sovereign/CHANGELOG.md
mkdir -p /usr/share/doc/sovereign/docs
cp -a "$tmp/rootfs/usr/share/doc/sovereign/docs/." /usr/share/doc/sovereign/docs/
install -m 0644 "$tmp/rootfs/usr/share/sovereign/sovereign.spec" /usr/share/sovereign/sovereign.spec
install -m 0644 "$tmp/rootfs/usr/share/sovereign/SHA256SUMS.payload" /usr/share/sovereign/SHA256SUMS.payload
install -d -m 0755 /usr/share/sovereign/images
for image in "$tmp/rootfs"/usr/share/sovereign/images/*.tar; do
  [[ -f "$image" ]] || continue
  install -m 0644 "$image" "/usr/share/sovereign/images/$(basename "$image")"
done

if (( LOAD_IMAGES == 1 )); then
  image_count="$(meta_value image_count)"
  if [[ "$image_count" == "0" ]]; then
    echo "No OCI image archives are included in this kit."
  else
    if command -v docker >/dev/null 2>&1; then
      for image in "$tmp/rootfs"/usr/share/sovereign/images/*.tar; do [[ -f "$image" ]] || continue; docker load --input "$image"; done
    elif command -v podman >/dev/null 2>&1; then
      for image in "$tmp/rootfs"/usr/share/sovereign/images/*.tar; do [[ -f "$image" ]] || continue; podman load --input "$image"; done
    else
      die "--load-images requested but neither docker nor podman is installed"
    fi
  fi
fi

systemctl daemon-reload
if (( ENABLE == 1 )); then
  systemctl enable sovereign-caddy.service sovereign.service
fi
if (( START == 1 )); then
  systemctl start sovereign-caddy.service
  systemctl start sovereign.service
fi

echo "Installed verified Sovereign $version ($arch) without network access."
echo "Review /etc/sovereign/*.dist, the private-network allowlist, and Docker/OCI runtime availability."
if (( ENABLE == 0 )); then
  echo "Services were not enabled. To enable: systemctl enable --now sovereign-caddy sovereign"
fi
