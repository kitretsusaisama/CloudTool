# P22 — Air-gapped installation implementation report

**Status:** source implementation delivered; G7 production qualification remains open.

## Scope

P22 implements roadmap item I3 (air-gapped install): signed offline distribution,
bundled Caddy, offline documentation/configuration, optional preloaded OCI image
archives, host-service packaging, and default-deny public IP policy for the two
systemd units.

## Delivered components

| Component | Implementation |
|---|---|
| Release builder | `scripts/build-airgap-kit.sh`; architecture/version/key checks; deterministic payload; Debian package; Ed25519 signatures |
| Trust chain | Out-of-band Ed25519 key; separately signed installer and release checksum inventory; inner payload SHA-256 inventory |
| Offline installer | `scripts/install-airgap-kit.sh`; signature/inventory verification; path/special-file rejection; config preservation; optional service activation |
| Caddy supply chain | `scripts/fetch-caddy-airgap.sh`; pinned 2.11.9 release and pinned checksum-list digest; extraction limited to the executable |
| Services | Bundled Caddy and Sovereign systemd units with `IPAddressDeny=any`, reviewed private ranges and systemd hardening |
| OCI images | Repeated `--image` inputs; local Docker/Podman load only; no registry pull |
| RPM | RPM spec template with architecture and install-time Caddy/systemd checks; no claim of a built RPM when `rpmbuild` is unavailable |
| Docs | Offline operator runbook and complete Markdown docs tree in the bundle |
| Qualification | Static verifier, signed-kit integration test, no-network Docker CI job, runtime egress qualification script |

## Local evidence

- P22 static source-contract verifier: **62/62 passed**.
- Signed-kit integration: passed Ed25519 signatures, release manifest, SHA-256
  inventory, Debian package build and metadata/dependency checks, maintainer
  script syntax, staged install, full docs, OCI image archive, payload tamper
  rejection and path-traversal rejection.
- `bash -n` passed for the builder, installer, Caddy fetcher and qualification scripts.
- Python syntax checks passed for the test and verifier scripts.
- GitHub Actions workflow parsed as valid YAML.
- `systemd-analyze verify` passed for both service units using temporary
  executable fixtures at their declared absolute `ExecStart` paths.

## Not executed here

This environment does not provide Cargo/rustc, a real Caddy binary, Docker,
Podman, rpmbuild, or a running systemd system manager. Therefore this report
does not claim:

- a real Sovereign Rust release binary was built;
- a real Caddy release binary was downloaded or its Caddyfile validated locally
  (the pinned HTTPS fetch was attempted but DNS resolution for github.com was
  unavailable in this execution environment);
- a customer release kit was produced from the real Sovereign and Caddy binaries;
- Caddy starts successfully under the production systemd sandbox;
- Docker `--network none` CI ran (it is configured in GitHub Actions, not run locally);
- cgroup-BPF IP filtering blocked a reachable public endpoint at runtime;
- RPM generation succeeded;
- disconnected VM install/upgrade/reboot/rollback acceptance passed.

## G7 acceptance gates

1. Run the `airgap-release-kit` CI job with locked Rust build and official Caddy fetch.
2. Verify release key fingerprint out of band; test install with network disabled.
3. Run on disconnected Debian/Ubuntu target image and supported RPM target image.
4. Confirm service account config access and Caddy validation; start both units.
5. Verify loopback and private peer traffic while a previously reachable public IP is blocked by the actual service cgroups.
6. Preload OCI images without a registry; deploy a representative workload.
7. Reboot and verify state, Caddy CA, configuration and service health persist.
8. Execute upgrade and rollback; retain OS/kernel/systemd/cgroup versions, bundle
   hashes, key fingerprint and signed operator evidence.

**Release decision:** do not enable production services merely because a bundle
was built. G7 must pass on the exact supported OS, architecture, kernel and
systemd matrix first.
