# Sovereign air-gapped installation

This document describes the P22 disconnected installation profile. The release
builder may use a connected, controlled network; **the target installation
host performs no downloads and does not need DNS or Internet access**.

P22 packages the Sovereign executable and a pinned Caddy reverse proxy,
configuration, systemd units, release metadata, and optional OCI/Docker image
archives. It does not bundle a kernel-specific Docker or Podman daemon. A host
runtime is an explicit platform prerequisite for container workloads; it is
not an installation prerequisite for the Sovereign control plane itself.

## 1. Trust and release artifacts

The complete Markdown documentation tree is installed under `/usr/share/doc/sovereign/docs/`; a quick-start copy is also present as `README.airgap.md` at the kit root. The release kit contains:

- `install-offline.sh` and its detached Ed25519 signature;
- `SHA256SUMS.release` and its detached Ed25519 signature;
- `bundle.meta` with version, architecture, Caddy pin, payload and image count;
- `sovereign-airgap-VERSION-ARCH.tar.gz`, with an inner SHA-256 inventory;
- `sovereign_VERSION_ARCH.deb` when built with Debian tooling;
- `sovereign-release-public.pem` as a convenience copy only.

The public key inside the kit is **not a trust anchor**. Obtain the release
public key or its SHA-256 fingerprint through an independently authenticated
channel (release ceremony, hardware-token handoff, or your organization's
trusted software repository). Compare it before installing. Do not verify a
release using a key that was received only inside the same release media.

### Verify and install

Run these commands on the disconnected target after copying the kit and the
separately trusted public key to the same directory:

```sh
# Compare this fingerprint with the out-of-band release value.
openssl pkey -pubin -in TRUSTED_RELEASE_PUBLIC.pem -outform DER | sha256sum

# Verify the installer BEFORE executing it.
openssl pkeyutl -verify -pubin -inkey TRUSTED_RELEASE_PUBLIC.pem \
  -rawin -in install-offline.sh -sigfile install-offline.sh.sig

# The installer verifies the signed release inventory and all artifacts again.
sudo bash install-offline.sh --public-key TRUSTED_RELEASE_PUBLIC.pem
```

The target OS must provide the local bootstrap utilities `openssl`, `coreutils`
(`sha256sum` and `install`), `tar`, `grep`, and `awk` (for Debian, `mawk` is a
supported provider). The Debian package declares its required system utility
packages; on a minimal image, stage these packages from approved OS installation
media before running the installer. No public package mirror is required. The
installer never invokes `curl`, `wget`, a package repository, a container
registry, or any network client. Release-manifest verification happens before archive
extraction or changes to system paths.

For a staging/test installation without root or systemd:

```sh
bash install-offline.sh --public-key TRUSTED_RELEASE_PUBLIC.pem \
  --destdir ./staged-root
```

The staging mode does not create users or enable services.

## 2. Build a release kit

Build the Sovereign binary in the controlled release environment using the
project's locked workspace build. Fetch Caddy only in that connected release
builder using the pinned downloader:

```sh
cargo build --release --locked -p sovereign --bin sovereign
scripts/fetch-caddy-airgap.sh --arch amd64 --out ./build/caddy
```

The downloader pins Caddy **2.11.9** and validates the official checksum file
against a separately committed SHA-256 digest before validating the binary.
It accepts only `amd64` and `arm64` archives and extracts only the `caddy`
executable. Never run this fetch script on the disconnected target.

Create the Ed25519 release key in a protected release environment. Prefer an
HSM or a dedicated signing host; do not commit the private key or copy it to
the target machine:

```sh
openssl genpkey -algorithm ED25519 -out release-private.pem
openssl pkey -in release-private.pem -pubout -out release-public.pem
```

Build the distribution:

```sh
scripts/build-airgap-kit.sh \
  --version 1.0.0 \
  --arch amd64 \
  --sovereign-bin target/release/sovereign \
  --caddy-bin build/caddy \
  --signing-key release-private.pem \
  --public-key release-public.pem \
  --out dist
```

To include pre-approved application images, repeat `--image` for each Docker
`save` or OCI archive:

```sh
scripts/build-airgap-kit.sh ... \
  --image ./images/api.tar \
  --image ./images/worker.tar
```

The builder validates the executable ELF architecture, Sovereign version,
Caddy version, input file types, and keypair. It creates the root filesystem,
inner payload checksums, Debian package, release manifest and signatures in a
temporary directory, verifies the signatures/checksums, and only then publishes
the kit directory. The builder refuses to overwrite an existing output path.

The Debian package has no network package dependencies beyond `systemd` and
can be installed from the copied `.deb` after the release signature and
checksum inventory have been verified. A RPM spec template is included at
`deploy/airgap/sovereign.spec`; build it in a compatible RPM release
environment and add the resulting RPM to your signed release inventory before
publishing. RPM generation is not silently emulated when `rpmbuild` is absent.

## 3. Services and networking

The kit installs two systemd units:

- `sovereign-caddy.service` runs the bundled Caddy binary;
- `sovereign.service` runs the Sovereign daemon and connects to the loopback
  Caddy admin API at `127.0.0.1:2019`.

Docker/Podman is optional for the control plane. The Sovereign unit does not
`Require=` or `Wants=` a Docker unit. Install and manage your approved OCI
runtime separately. If image archives were included, load them after runtime
installation:

```sh
sudo bash install-offline.sh --public-key TRUSTED_RELEASE_PUBLIC.pem \
  --load-images
```

The installer chooses Docker first, then Podman. It never performs a registry
pull. `--load-images` fails if archives exist but neither local runtime is
installed. You can also manually load approved files from
`/usr/share/sovereign/images/` after installation.

Both systemd services use `IPAddressDeny=any`, then allow loopback and common
private-site ranges (`10/8`, `172.16/12`, `192.168/16`, IPv6 ULA and link-local).
Systemd's IP address access filters use cgroup BPF and filter both outgoing
destinations and incoming sources. The kernel, cgroup mode and systemd build
must support the feature. A parsed unit is not proof that the running kernel
is enforcing it.

**Before enabling services on a production host:**

1. Check that the kernel and systemd support IP address access filters and
   cgroup BPF. Run the project's P22 egress qualification on the target image.
2. Add site-specific private prefixes through a reviewed systemd drop-in if
   the network is outside the defaults. Do not remove `IPAddressDeny=any` to
   make connectivity work.
3. Confirm the Sovereign listener, Caddy public listener, agent endpoints,
   HA peer addresses, and private upstream addresses are inside the allowlist.
4. Confirm DNS is supplied by the host resolver and that its destination is
   allowed. For a resolver outside the listed private ranges, add only that
   resolver address.
5. Confirm there is no outbound proxy or local forwarder that can relay
   Internet traffic on behalf of the service.

Example reviewed drop-in for a site-specific private subnet:

```ini
# /etc/systemd/system/sovereign.service.d/site-network.conf
[Service]
IPAddressAllow=198.18.0.0/15
IPAddressAllow=fd42:1234:5678::/48
```

Create a separate, equally reviewed drop-in for `sovereign-caddy.service` if
Caddy needs the same network. Restart both services after a policy change.

## 4. TLS and certificate handling

The bundled Caddyfile uses `tls internal` and a loopback-only admin API. Caddy
will create and persist its internal CA under the service state directory. It
does not require Let's Encrypt or public ACME connectivity. Clients must trust
the Caddy internal root CA through the organization's certificate deployment
process. The installer does not copy private CA keys into user home
 directories or export them automatically.

If the site requires an enterprise-issued certificate, replace the Caddy TLS
configuration using the site's approved secret/certificate provisioning
process. Keep private key files outside the signed release bundle and restrict
them to the Caddy service identity.

## 5. Configuration and upgrades

Default configuration is installed at `/etc/sovereign/`. The tar installer
never overwrites existing `sovereign.toml` or `Caddyfile`; it writes a `.dist`
file for operator review. The Debian package declares both files as conffiles,
so dpkg prompts/preserves local modifications according to its normal policy.

The installer validates the installed Caddyfile as the `sovereign` service
identity, then runs `systemd-analyze verify` on both installed systemd units
before daemon reload. It does not enable or start services unless the operator supplies
`--enable-services` or `--start-services`. Enabling and starting are separate
from package installation so a disconnected host is not unexpectedly exposed
on a listener or started with a default private-network allowlist.

The package removal scripts stop services but deliberately preserve
`/var/lib/sovereign`, `/var/lib/sovereign-caddy`, `/var/log/sovereign`, and
Caddy's internal CA data. Removing the package is not a data wipe.

## 6. Offline qualification and operational boundary

P22's automated offline test builds a signed kit, validates its signatures,
installs it into a staging root, verifies all installed files, and proves that
modified payload data is rejected. CI also runs systemd unit validation and a
network-isolated install test where the runner supports a no-network sandbox.

Those tests do not establish full production qualification. Before approving a
site image, perform a disconnected-VM drill on the exact OS/kernel/systemd
combination and verify:

- install, upgrade and rollback from removable media;
- Caddy starts and serves an internal TLS certificate;
- the Sovereign daemon reaches only intended loopback/private peers;
- public egress is denied by systemd at runtime, not merely by unit text;
- DNS, HA peers, agents and private upstreams still work;
- included OCI image archives load without registry access;
- host reboot preserves state and internal CA data;
- restore and rollback procedures work with the P18/P21 database and DR
  constraints.

A true disconnected-site acceptance record must include OS image digest,
kernel/systemd versions, cgroup mode, architecture, release key fingerprint,
bundle hashes, test logs, observed egress results, and operator sign-off.
Until this drill is complete, P22 is source-implemented but not production
qualified.
