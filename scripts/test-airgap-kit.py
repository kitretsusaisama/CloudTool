#!/usr/bin/env python3
"""Build, verify, stage-install, and tamper-test a real signed P22 kit."""
from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def run(args: list[str], *, check: bool = True, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(args, cwd=cwd, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False)
    if check and result.returncode != 0:
        raise RuntimeError(f"command failed ({result.returncode}): {' '.join(args)}\n{result.stdout}")
    return result


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--keep-work", action="store_true")
    parser.add_argument("--artifact-dir", type=Path, help="retain the generated kit and keys here for external network-isolation tests")
    args = parser.parse_args()
    machine = platform.machine().lower()
    arch = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(machine)
    if arch is None:
        print(f"P22 integration test skipped: unsupported host architecture {machine}")
        return 0
    for tool in ("openssl", "cc", "dpkg-deb", "tar", "sha256sum"):
        if shutil.which(tool) is None:
            raise RuntimeError(f"required test tool missing: {tool}")

    work_obj = tempfile.TemporaryDirectory(prefix="sovereign-p22-test-") if args.artifact_dir is None else None
    work = Path(work_obj.name) if work_obj is not None else args.artifact_dir.resolve()
    if work.exists() and any(work.iterdir()):
        raise RuntimeError(f"artifact directory must be absent or empty: {work}")
    work.mkdir(parents=True, exist_ok=True)
    try:
        def compile_stub(path: Path, name: str, version: str) -> None:
            source = work / f"{path.name}.c"
            source.write_text(
                "#include <stdio.h>\n#include <string.h>\n"
                "int main(int argc, char **argv) {\n"
                " if (argc > 1 && (strcmp(argv[1], \"--version\") == 0 || strcmp(argv[1], \"version\") == 0)) {\n"
                f"  puts(\"{name} {version}\"); return 0;\n"
                " }\n"
                f" puts(\"{name} airgap-test\"); return 0;\n"
                "}\n"
            )
            run(["cc", "-O2", str(source), "-o", str(path)])

        sovereign = work / "sovereign"
        caddy = work / "caddy"
        compile_stub(sovereign, "sovereign", "22.0.0-test")
        compile_stub(caddy, "Caddy", "v2.11.9")
        private = work / "release-private.pem"
        public = work / "release-public.pem"
        run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(private)])
        run(["openssl", "pkey", "-in", str(private), "-pubout", "-out", str(public)])
        # A small local Docker/OCI-compatible image archive proves that optional
        # image payloads are included and survive the inner manifest check.
        import tarfile
        image_archive = work / "test-image.tar"
        with tarfile.open(image_archive, "w") as archive:
            image_readme = work / "image-metadata.txt"
            image_readme.write_text("OCI image fixture; not a runnable container image.\n")
            archive.add(image_readme, arcname="manifest.json")
        kit_root = work / "dist"
        build = [
            str(ROOT / "scripts/build-airgap-kit.sh"),
            "--version", "22.0.0-test", "--arch", arch,
            "--sovereign-bin", str(sovereign), "--caddy-bin", str(caddy),
            "--signing-key", str(private), "--public-key", str(public),
            "--image", str(image_archive),
            "--out", str(kit_root),
        ]
        result = run(build)
        print(result.stdout.strip())
        kit = kit_root / f"sovereign-airgap-22.0.0-test-{arch}"
        if not kit.is_dir():
            raise AssertionError("builder did not publish kit directory")
        run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public), "-rawin", "-in", str(kit / "install-offline.sh"), "-sigfile", str(kit / "install-offline.sh.sig")])
        run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public), "-rawin", "-in", str(kit / "SHA256SUMS.release"), "-sigfile", str(kit / "SHA256SUMS.release.sig")])
        run(["sha256sum", "-c", "SHA256SUMS.release"], cwd=kit)
        deb = kit / f"sovereign_22.0.0-test_{arch}.deb"
        run(["dpkg-deb", "--info", str(deb)])
        deb_arch = run(["dpkg-deb", "-f", str(deb), "Architecture"]).stdout.strip()
        deb_depends = run(["dpkg-deb", "-f", str(deb), "Depends"]).stdout
        if deb_arch != arch:
            raise AssertionError(f"Debian package architecture mismatch: {deb_arch} != {arch}")
        for dependency in ("systemd", "passwd", "util-linux", "coreutils", "grep", "mawk", "openssl", "tar"):
            if dependency not in deb_depends:
                raise AssertionError(f"Debian package omits offline dependency {dependency}: {deb_depends}")
        maintainer = work / "deb-control"
        run(["dpkg-deb", "--control", str(deb), str(maintainer)])
        run(["sh", "-n", str(maintainer / "postinst")])
        staged = work / "staged-root"
        install = run([
            "bash", str(kit / "install-offline.sh"),
            "--public-key", str(public), "--destdir", str(staged),
        ])
        print(install.stdout.strip())
        expected = (
            "usr/bin/sovereign",
            "usr/lib/sovereign/bin/caddy",
            "usr/lib/systemd/system/sovereign.service",
            "usr/lib/systemd/system/sovereign-caddy.service",
            "etc/sovereign/sovereign.toml",
            "etc/sovereign/Caddyfile",
            "usr/share/sovereign/SHA256SUMS.payload",
            "usr/share/sovereign/images/image-001.tar",
            "usr/share/doc/sovereign/docs/README.md",
        )
        missing = [item for item in expected if not (staged / item).is_file()]
        if missing:
            raise AssertionError(f"staged install missing files: {missing}")
        if not os.access(staged / "usr/bin/sovereign", os.X_OK):
            raise AssertionError("Sovereign binary lost executable mode")

        # Mutate one byte in the payload; a trusted signature over the original
        # manifest must make the offline installer refuse it before extraction.
        tampered = work / "tampered-kit"
        shutil.copytree(kit, tampered)
        payload = next(tampered.glob("sovereign-airgap-*.tar.gz"))
        with payload.open("r+b") as stream:
            first = stream.read(1)
            stream.seek(0)
            stream.write(bytes([first[0] ^ 0x01]))
        failed = run([
            "bash", str(tampered / "install-offline.sh"),
            "--public-key", str(public), "--destdir", str(work / "should-not-exist"),
        ], check=False)
        if failed.returncode == 0 or "failed SHA-256" not in failed.stdout:
            raise AssertionError(f"tampered payload was not rejected: {failed.stdout}")

        # Re-sign a deliberately hostile archive to exercise the installer's
        # path/type parser independently of the outer digest check.
        hostile = work / "hostile-kit"
        shutil.copytree(kit, hostile)
        hostile_payload = next(hostile.glob("sovereign-airgap-*.tar.gz"))
        import tarfile
        escaped_file = work / "escaped.txt"
        escaped_file.write_text("must never be extracted outside staging\n")
        with tarfile.open(hostile_payload, "w:gz") as archive:
            archive.add(escaped_file, arcname="../escaped.txt")
        manifest_path = hostile / "SHA256SUMS.release"
        updated_lines = []
        for line in manifest_path.read_text().splitlines():
            _digest, filename = line.split("  ", 1)
            if filename == hostile_payload.name:
                digest = hashlib.sha256(hostile_payload.read_bytes()).hexdigest()
                updated_lines.append(f"{digest}  {filename}")
            else:
                updated_lines.append(line)
        manifest_path.write_text("\n".join(sorted(updated_lines, key=lambda row: row.split("  ", 1)[1])) + "\n")
        hostile_signature = run([
            "openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(private),
            "-in", str(manifest_path), "-out", str(hostile / "SHA256SUMS.release.sig"),
        ])
        hostile_stage = work / "hostile-stage"
        failed = run([
            "bash", str(hostile / "install-offline.sh"),
            "--public-key", str(public), "--destdir", str(hostile_stage),
        ], check=False)
        if failed.returncode == 0 or "archive traversal rejected" not in failed.stdout:
            raise AssertionError(f"signed path-traversal archive was not rejected: {failed.stdout}")
        if hostile_stage.exists() and any(hostile_stage.iterdir()):
            raise AssertionError("hostile archive modified destination before rejection")

        print("P22 signed-kit integration test: signatures, Debian package, full docs, OCI payload, staging install, digest tamper and path-traversal rejection passed")
        if args.artifact_dir is not None or args.keep_work:
            print(f"retained test workspace: {work}")
        return 0
    finally:
        if work_obj is not None:
            work_obj.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
