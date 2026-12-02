# 22 — Air-gapped installation and offline release kit

**Feature:** Install and operate the Sovereign control plane without public
Internet access.
**Roadmap source:** `docs/phase-03-v2.md` §I3 — “Air-gapped install (offline
binary + offline docs)”.
**Scope:** Signed release kit, bundled Caddy binary, offline Debian package,
portable root-filesystem payload, offline configuration/docs, optional OCI image
archives, and default-deny public network policy for the two systemd services.
**Depends on:** P21 HA topology for private peer networking; P18 DR procedures
for preserving and moving control-plane data. P21/P18 live qualification remains
independent and is not implied by this phase.
**Gate:** G7 — disconnected installation and runtime egress verification.

P22 has a source implementation and a passing local signed-kit integration
test. It is **not production-qualified** until the disconnected VM and actual
systemd egress drills described below pass on supported target images.

## 1. Existing problems addressed

The legacy `crates/sovereign/src/scripts/install.sh` requires curl and fetches
the Sovereign executable, checksum list, and optional signature bundle at
installation time. It assumes the system Caddy package and uses a different
configuration/service path from the new P22 bundled profile. That contract
cannot install a host with no external network.

The air-gap profile also corrects two operational integration issues:

- `sovereign.toml` uses the actual `DaemonConfig` keys `listen` and
  `proxy_engine`, not the ignored legacy keys `bind` and `runtime`.
- Docker is optional for the control-plane service. The unit does not require a
  `docker.service`; application containers still require an independently
  provisioned Docker/Podman/OCI runtime and local image content.

## 2. Package layout

The root filesystem payload contains:

```text
usr/bin/sovereign
usr/lib/sovereign/bin/caddy
usr/lib/systemd/system/sovereign.service
usr/lib/systemd/system/sovereign-caddy.service
etc/sovereign/sovereign.toml
etc/sovereign/Caddyfile
usr/share/doc/sovereign/air-gapped-install.md
usr/share/doc/sovereign/CHANGELOG.md
usr/share/doc/sovereign/docs/**
usr/share/sovereign/sovereign.spec
usr/share/sovereign/SHA256SUMS.payload
usr/share/sovereign/images/*.tar          # optional OCI/Docker archives
```

The distribution wraps the payload with:

- `bundle.meta` — format, release version, architecture, Caddy version, payload
  filename, package filename, image count and public-key fingerprint;
- `SHA256SUMS.release` and `.sig` — Ed25519-signed outer artifact inventory;
- `install-offline.sh` and `.sig` — detached signature for the installer;
- `sovereign-release-public.pem` — informational key copy only;
- `sovereign_VERSION_ARCH.deb` — Debian package when dpkg-deb is available.

The RPM spec is supplied for an RPM release builder; it validates the payload
architecture and performs Caddy/systemd preflight at install time, but it is not
represented as a built RPM when `rpmbuild` is absent. Docker/Podman daemons are not bundled because
they are coupled to the target kernel, storage driver and cgroup setup. They
remain optional host prerequisites for deploying containers.

## 3. Trust chain

The trust root is an Ed25519 keypair held by release engineering. The private
key is never placed in the kit. The operator obtains the public key or its DER
SHA-256 fingerprint over an independent authenticated channel.

Before running the installer, the operator verifies the detached installer
signature. The installer then verifies the signed outer checksum manifest and
every listed release artifact. It validates the payload's inner file inventory
before extraction. It rejects absolute paths, parent traversal, and archive
special files. A one-byte payload alteration must fail before the destination
root is modified.

The included public key is for fingerprint comparison only; trusting a key
solely because it is inside the same bundle would be a circular trust check.

## 4. Caddy supply chain

The connected release builder uses `scripts/fetch-caddy-airgap.sh` to fetch the
pinned official Caddy **2.11.9** binary for `amd64` or `arm64`. The downloader
validates a committed digest of the official checksum-list asset, validates
the selected binary checksum, rejects unexpected archive members, and checks
the executable's reported version. No Caddy fetch occurs on the target host.

Changing the Caddy version or checksum requires a reviewed release update,
compatibility validation and a change-log entry.

## 5. Services and network isolation

`sovereign-caddy.service` runs the bundled binary as the unprivileged
`sovereign` identity, exposes the loopback-only admin API, persists Caddy's
internal PKI under `/var/lib/sovereign-caddy`, and uses systemd hardening.
`sovereign.service` connects to `http://127.0.0.1:2019`, uses the supported
Sovereign config fields, and does not have a hard dependency on Docker.

Both services set `IPAddressDeny=any`, followed by explicit allowances for
loopback, RFC1918, IPv6 ULA and link-local ranges. These rules are intended to
block public egress while allowing the private-site control plane, agents,
upstreams and HA peers. The site must add any non-standard internal network and
resolver addresses through a reviewed systemd drop-in. Do not remove the deny
rule to fix a missing route.

Systemd IP access controls depend on cgroup BPF support. Unit parsing and
`systemd-analyze verify` prove configuration acceptance, not actual packet
filter enforcement. `scripts/qualify-airgap-network.sh` verifies loopback
continuity and blocks a public-IP probe that is first shown reachable outside
the transient filtered unit. It requires root, cgroup v2, a running systemd
manager and working public egress for its baseline; exit 77 means the result is
unqualified, not passed.

## 6. Offline image handling

The builder accepts repeated `--image FILE` arguments and includes each
Docker-save or OCI archive in the signed payload. The installer can load them
using `--load-images`, choosing local Docker then local Podman. No registry pull
is attempted. The archives remain under `/usr/share/sovereign/images/` for
operator inspection and later reload.

Container deployment in a disconnected environment is only possible when the
host has a supported runtime and the required image digests are present in the
signed kit. The package does not install a kernel-specific runtime or silently
pull missing images.

## 7. Operator configuration and lifecycle

The tar installer preserves existing `/etc/sovereign/sovereign.toml` and
`Caddyfile`; it writes new defaults as `.dist` files. The Debian package marks
both as conffiles. The installer does not enable or start either systemd unit
unless the operator explicitly requests it. Package removal stops services but
never deletes state, logs, or the Caddy internal CA.

The default Caddyfile uses `tls internal`; clients must be provisioned with the
internal CA through the site's normal trust distribution process. No public
ACME endpoint is contacted.

## 8. Implementation status

| Sub-phase | Scope | Source status | Qualification |
|---|---|---|---|
| P22.01 | Deterministic filesystem payload + package layout | Implemented | Local package metadata tested |
| P22.02 | Ed25519 signed manifest + offline install and tamper rejection | Implemented | Local integration test passed |
| P22.03 | Bundled pinned Caddy + systemd service | Implemented | Host Caddy binary not available in this environment |
| P22.04 | Public egress deny/private network allowlist | Implemented in units + qualification script | Target runtime BPF test pending |
| P22.05 | Bundled docs/config + optional image archives | Implemented | Local archive test passed; real OCI load pending |
| P22.06 | CI no-network installation test | CI job added | CI execution pending |
| P22.07 | Disconnected VM install/upgrade/reboot/egress drill | Not run | Required for G7 |

Local verification in this environment:

- P22 static contract: 62 checks passed.
- P22 signed-kit integration: ELF architecture/version checks, Ed25519
  signatures, checksum inventory, Debian package construction, image payload,
  staged installation and tamper rejection passed.
- `bash -n` and Python bytecode syntax checks passed.
- `systemd-analyze verify` passed for both P22 service units using temporary
  executable fixtures at their declared `ExecStart` paths. This validates the
  unit syntax and dependency graph, not a running systemd manager.
- The system installer validates the installed Caddyfile as the service account
  before validating the units and reloading systemd.
- The CI release job additionally validates the real pinned Caddy binary
  against the bundled Caddyfile before its no-network installation test.
- No Rust/Cargo build is part of the local packaging-script test because the real
  release binary must be built by the Rust CI pipeline. This environment does
  not have Cargo/rustc or the actual Caddy executable, so no real release binary
  or distributable customer kit has been produced here.

## 9. G7 acceptance criteria

G7 cannot close until all criteria pass on the supported OS/architecture matrix:

1. Build the release from the locked Rust workspace and pinned Caddy binary.
2. Verify the release key fingerprint through an independent channel and
   verify both detached signatures.
3. Install the Debian package and tar kit on a disconnected VM with no DNS or
   Internet access; no script attempts a public fetch.
4. Upgrade over a prior release while preserving local config, database state,
   logs and the Caddy internal CA.
5. Start Sovereign/Caddy and deploy using preloaded local images and a
   separately installed OCI runtime.
6. Prove that loopback and the exact private allowlist work, while a known
   reachable public IP fails from the systemd service cgroups.
7. Reboot, repeat health checks, and execute the documented rollback/recovery
   procedure.
8. Preserve OS image digest, kernel/systemd/cgroup versions, key fingerprint,
   bundle hashes, install logs, egress evidence, image digests and operator
   approval.
