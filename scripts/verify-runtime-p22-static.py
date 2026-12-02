#!/usr/bin/env python3
"""Static contract checks for the Sovereign P22 air-gapped installation kit."""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks = 0
failures: list[str] = []


def check(name: str, condition: bool) -> None:
    global checks
    checks += 1
    if not condition:
        failures.append(name)


builder = (ROOT / "scripts/build-airgap-kit.sh").read_text()
installer = (ROOT / "scripts/install-airgap-kit.sh").read_text()
fetcher = (ROOT / "scripts/fetch-caddy-airgap.sh").read_text()
service = (ROOT / "deploy/airgap/sovereign.service").read_text()
caddy_service = (ROOT / "deploy/airgap/sovereign-caddy.service").read_text()
config = (ROOT / "deploy/airgap/sovereign.toml").read_text()
caddyfile = (ROOT / "crates/sovereign/src/scripts/Caddyfile").read_text()
docs = (ROOT / "docs/air-gapped-install.md").read_text()
spec = (ROOT / "deploy/airgap/sovereign.spec").read_text()
workflow = (ROOT / ".github/workflows/ci.yml").read_text()
offline_runner = (ROOT / "tests/airgap/run-offline-install.sh").read_text()

# Release construction and signing.
check("builder requires pinned release version and arch", "--version" in builder and "--arch" in builder)
check("builder validates ELF binary class", '[[ "$desc" == *ELF* ]]' in builder)
check("builder validates machine architecture", 'readelf -h' in builder and 'expected_machine' in builder)
check("builder validates Sovereign version", 'SOVEREIGN_BIN" --version' in builder)
check("builder pins Caddy version", '"2.11.9"' in builder)
check("builder validates Ed25519 keypair", 'openssl pkeyutl -sign -rawin' in builder and 'cmp -s' in builder)
check("builder preflights all invoked core utilities", 'stat cmp awk find sort xargs' in builder)
check("builder emits signed release inventory", 'SHA256SUMS.release.sig' in builder)
check("builder emits signed installer", 'install-offline.sh.sig' in builder)
check("builder creates inner payload inventory", 'SHA256SUMS.payload' in builder)
check("builder rejects output overwrite", 'output already exists' in builder)
check("builder supports offline image archives", '--image' in builder and 'images/' in builder)
check("builder creates Debian package with offline utility dependencies", all(dep in builder for dep in ('coreutils', 'util-linux', 'openssl', 'tar', 'mawk')) and 'Requires=docker' not in builder)
check("Debian maintainer script validates Caddy and systemd units", 'caddy validate --config /etc/sovereign/Caddyfile' in builder and 'systemd-analyze verify' in builder)
check("RPM spec exists and declares offline runtime dependencies", 'deploy/airgap/sovereign.spec' in builder and all(dep in spec for dep in ('Requires:       systemd', 'Requires:       util-linux', 'BuildRequires:  binutils')))
check("RPM spec checks payload executable architecture", 'expected_machine' in spec and 'readelf -h' in spec)
check("RPM spec validates Caddy config before daemon reload", 'caddy validate --config /etc/sovereign/Caddyfile' in spec and 'systemd-analyze verify' in spec)

# Installer's no-network and authenticity contract.
check("installer verifies manifest signature", 'SHA256SUMS.release.sig' in installer and 'pkeyutl -verify' in installer)
check("installer checks release hashes", 'sha256sum -c SHA256SUMS.release' in installer)
check("installer verifies payload hashes", 'sha256sum -c usr/share/sovereign/SHA256SUMS.payload' in installer)
check("installer contains no network client calls", not re.search(r'(?m)^\s*(curl|wget|git|apt-get|dnf|yum)(?:\s|$)', installer))
check("installer rejects absolute archive paths", '"$member" != /*' in installer)
check("installer rejects archive traversal", 'archive traversal rejected' in installer)
check("installer rejects special files", 'special file' in installer)
check("installer binds signing key fingerprint", 'public_key_fingerprint' in installer and 'actual_key_fingerprint' in installer)
check("installer validates bundle architecture", 'unsupported bundle architecture' in installer)
check("installer supports non-root staging", '--destdir' in installer)
check("installer preserves operator config", '.dist' in installer and 'Preserved /etc/sovereign/' in installer)
check("new configs are group-readable but not world-readable", 'root -g sovereign -m 0640' in installer)
check("installer does not broaden existing config permissions", 'runuser -u sovereign -- test -r' in installer)
check("installer does not enable by default", 'ENABLE=0' in installer)
check("installer validates systemd units", 'systemd-analyze verify' in installer)
check("installer validates installed Caddy config as service identity", 'caddy validate --config /etc/sovereign/Caddyfile' in installer and 'runuser -u sovereign -- env' in installer)
check("Caddy unit repeats config validation on service start", 'ExecStartPre=/usr/lib/sovereign/bin/caddy validate --config /etc/sovereign/Caddyfile' in caddy_service)
check("installer supports local OCI load only", '--load-images' in installer and 'docker load --input' in installer and 'podman load --input' in installer)
check("installer never performs registry pull", not re.search(r'\bdocker\s+pull\b|\bpodman\s+pull\b', installer))

# Pinned upstream acquisition is release-builder-only and checksum anchored.
check("Caddy fetch requires HTTPS", "--proto '=https'" in fetcher and '--tlsv1.2' in fetcher)
check("Caddy fetch pins checksum-file digest", bool(re.search(r'CADDY_CHECKSUMS_SHA256="[0-9a-f]{64}"', fetcher)))
check("Caddy fetch extracts only binary", ' -xzf "$tmp/$asset" -C "$tmp/unpacked" caddy' in fetcher)
check("Caddy fetch validates executable version", 'unpacked/caddy' in fetcher and 'version_output' in fetcher and '2.11.9' in fetcher)

# systemd and network policy.
for label, unit in (("Sovereign", service), ("Caddy", caddy_service)):
    check(f"{label} denies public IP access by default", "IPAddressDeny=any" in unit)
    check(f"{label} allows loopback", "IPAddressAllow=localhost" in unit)
    check(f"{label} allows private RFC1918 networks", all(prefix in unit for prefix in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")))
    check(f"{label} runs as sovereign identity", "User=sovereign" in unit and "Group=sovereign" in unit)
    check(f"{label} uses systemd hardening", all(x in unit for x in ("NoNewPrivileges=true", "ProtectSystem=strict", "PrivateTmp=true")))
check("Sovereign does not require Docker service", "Requires=docker.service" not in service and "Wants=docker.service" not in service)
check("Sovereign uses loopback Caddy admin API", "CADDY_ADMIN_URL=http://127.0.0.1:2019" in service)
check("Caddy uses loopback-only admin and internal TLS", "admin localhost:2019" in caddyfile and "tls internal" in caddyfile)
check("config uses supported DaemonConfig keys", 'listen = ' in config and 'proxy_engine = ' in config and 'bind = ' not in config)
check("docs require out-of-band key trust", "out-of-band" in docs and "not a trust anchor" in docs)
check("docs bundle the full Markdown doc tree", 'docs' in builder and 'cp -a "$ROOT/docs"' in builder)
check("runtime egress qualification script exists", (ROOT / "scripts/qualify-airgap-network.sh").is_file())
check("CI performs an actually network-isolated install", 'docker run --rm --network none' in workflow)
check("network-isolated installer receives trust key out-of-band", 'release-public.pem:/key/release-public.pem:ro' in workflow and 'bash /run-offline-install.sh' in workflow)
check("network-isolated runner validates installed files", '/usr/share/doc/sovereign/docs/README.md' in offline_runner and '/usr/lib/sovereign/bin/caddy' in offline_runner)
check("CI validates the real pinned Caddyfile", 'validate --config crates/sovereign/src/scripts/Caddyfile' in workflow)
check("docs state live qualification pending", "not production" in docs and "disconnected-VM drill" in docs)

if failures:
    print(f"P22 static verification: {checks - len(failures)}/{checks} passed")
    for failure in failures:
        print(f"FAIL: {failure}")
    sys.exit(1)
print(f"P22 static verification: {checks}/{checks} passed")
