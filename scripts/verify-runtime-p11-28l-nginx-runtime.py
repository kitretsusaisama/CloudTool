#!/usr/bin/env python3
"""Optional real Nginx parser smoke using the exact Rust renderer template.

Requires nginx and openssl. Extracts render_remote_route_conf's raw template,
expands its fixed placeholders, creates valid client mTLS credentials, wraps
the snippet in a standalone http{} config, and runs nginx -t. No live Nginx
configuration is read, written, reloaded, or contacted.
"""
from pathlib import Path
import base64
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "crates/sovereign-proxy-nginx/src/render.rs"
source = SOURCE.read_text()
match = re.search(r"Ok\(format!\(\s*r#\"(.*?)\"#\s*\)\s*\)", source, re.S)
if not match:
    print("FAIL could not extract remote Nginx renderer raw template")
    sys.exit(1)
nginx = shutil.which("nginx")
openssl = shutil.which("openssl")
if not nginx or not openssl:
    print("SKIP P11.28l real Nginx syntax smoke: nginx and/or openssl unavailable")
    sys.exit(0)
template = match.group(1).replace("{{", "{").replace("}}", "}")

with tempfile.TemporaryDirectory(prefix="sovereign-p11-28l-") as directory:
    root = Path(directory)
    ca_key = root / "ca.key"
    ca_cert = root / "ca.pem"
    client_key = root / "client.key"
    client_csr = root / "client.csr"
    client_cert = root / "client.crt"
    ext = root / "client.ext"

    commands = [
        [openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(ca_key),
         "-out", str(ca_cert), "-subj", "/CN=Sovereign P11.28l Test CA", "-days", "2"],
        [openssl, "req", "-newkey", "rsa:2048", "-nodes", "-keyout", str(client_key),
         "-out", str(client_csr), "-subj", "/CN=Sovereign P11.28l Proxy Client"],
    ]
    for command in commands:
        result = subprocess.run(command, capture_output=True, text=True, timeout=15)
        if result.returncode:
            print("FAIL OpenSSL fixture generation: " + result.stderr[-1000:])
            sys.exit(1)
    ext.write_text("basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\nkeyUsage=digitalSignature,keyEncipherment\n")
    result = subprocess.run([
        openssl, "x509", "-req", "-in", str(client_csr), "-CA", str(ca_cert),
        "-CAkey", str(ca_key), "-CAcreateserial", "-out", str(client_cert),
        "-days", "2", "-extfile", str(ext),
    ], capture_output=True, text=True, timeout=15)
    if result.returncode:
        print("FAIL OpenSSL client certificate signing: " + result.stderr[-1000:])
        sys.exit(1)

    for path in (ca_key, client_key, ca_cert, client_cert):
        path.chmod(0o600)
    host = "preflight.example.com"
    upstream_name = "sovereign_remote_" + hashlib.sha256(
        f"{host}\0{ '127.0.0.1:19091' }\0agent-01.fleet.internal\0{ca_cert}\0{client_cert}\0{client_key}".encode()
    ).hexdigest()[:24]
    replacements = {
        "{upstream_name}": upstream_name,
        "{upstream}": "127.0.0.1:19091",
        "{host}": host,
        "{tls_server_name}": "agent-01.fleet.internal",
        "{ca_path}": str(ca_cert),
        "{client_certificate_path}": str(client_cert),
        "{client_key_path}": str(client_key),
        "{timeout_secs}": "30",
    }
    snippet = template
    for key, value in replacements.items():
        snippet = snippet.replace(key, value)
    if re.search(r"\{[a-z_]+\}", snippet):
        print("FAIL unresolved Rust renderer placeholder remains in Nginx config")
        sys.exit(1)
    if "proxy_ssl_verify on;" not in snippet or "proxy_ssl_certificate_key" not in snippet:
        print("FAIL generated candidate omitted mandatory mTLS directives")
        sys.exit(1)

    # Exercise the mixed local + remote + control-probe config produced by
    # the 28l typed renderer, including the 64-hex per-host readback location.
    local_route = (
        "upstream sovereign_app_8080 { server 127.0.0.1:8080; }\n"
        "server { listen 80; server_name local.example.com; location / { "
        "proxy_pass http://sovereign_app_8080; } }\n"
    )
    token = hashlib.sha256(host.encode()).hexdigest()
    candidate_digest = hashlib.sha256(snippet.encode()).hexdigest()
    remote_probe = (
        "server {\n"
        "  listen 127.0.0.1:20191 default_server;\n"
        "  server_name _;\n"
        "  location /__sovereign_remote_generation/ { allow 127.0.0.1; deny all; return 404; }\n"
        f"  location = /__sovereign_remote_generation/{token} {{ allow 127.0.0.1; deny all; default_type application/json; return 200 '{{\"generation\":1,\"route_present\":true,\"candidate_sha256\":\"{candidate_digest}\"}}'; }}\n"
        "}\n"
    )
    active_probe = (
        "server { listen 127.0.0.1:20190 default_server; server_name _; "
        "location = /__sovereign_generation { default_type application/json; "
        "return 200 '{\"generation\":2,\"sha256\":\"" + "a" * 64 + "\",\"route_count\":2}'; } }\n"
    )
    config = root / "nginx.conf"
    mixed_config = (
        "worker_processes 1;\n"
        "error_log stderr;\n"
        f"pid {root / 'nginx.pid'};\n"
        "events { worker_connections 128; }\n"
        "http {\n" + local_route + snippet + remote_probe + active_probe + "}\n"
    )
    config.write_text(mixed_config)
    config.chmod(0o600)
    result = subprocess.run(
        [nginx, "-t", "-c", str(config), "-p", str(root) + "/"],
        capture_output=True, text=True, timeout=15,
        env={"PATH": os.environ.get("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")},
    )
    if result.returncode:
        print("FAIL actual Nginx rejected mixed local/remote/probe config:\n" + result.stdout[-1000:] + result.stderr[-2000:])
        sys.exit(1)

    # A second candidate models a route tombstone: public server block absent,
    # but the loopback probe still exposes the generation and route absence.
    tombstone_probe = remote_probe.replace(
        f"location = /__sovereign_remote_generation/{token} {{ allow 127.0.0.1; deny all; default_type application/json; return 200 '{{\"generation\":1,\"route_present\":true,\"candidate_sha256\":\"{candidate_digest}\"}}'; }}",
        f"location = /__sovereign_remote_generation/{token} {{ allow 127.0.0.1; deny all; default_type application/json; return 200 '{{\"generation\":2,\"route_present\":false,\"candidate_sha256\":null}}'; }}",
    )
    tombstone_config = root / "nginx-tombstone.conf"
    tombstone_config.write_text(
        "worker_processes 1;\nerror_log stderr;\n"
        f"pid {root / 'nginx-tombstone.pid'};\n"
        "events { worker_connections 128; }\n"
        "http {\n" + local_route + tombstone_probe + active_probe + "}\n"
    )
    tombstone_config.chmod(0o600)
    tombstone_result = subprocess.run(
        [nginx, "-t", "-c", str(tombstone_config), "-p", str(root) + "/"],
        capture_output=True, text=True, timeout=15,
        env={"PATH": os.environ.get("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")},
    )
    if tombstone_result.returncode:
        print("FAIL actual Nginx rejected remote-route tombstone config:\n" + tombstone_result.stdout[-1000:] + tombstone_result.stderr[-2000:])
        sys.exit(1)


    # Nginx rejects a single config comment beyond its parser line buffer. The
    # generated provenance manifest is therefore split into bounded 3,000-byte
    # base64 chunks. Exercise the full 2 MiB decoded manifest limit (not just a
    # toy short header) against the actual installed parser.
    chunk_size_match = re.search(r"REMOTE_MANIFEST_CHUNK_BYTES: usize = (\d+);", source)
    manifest_max_match = re.search(r"MAX_REMOTE_MANIFEST_BYTES: usize = (\d+) \* 1024 \* 1024;", source)
    if not chunk_size_match or not manifest_max_match:
        print("FAIL could not extract Rust remote manifest bounds")
        sys.exit(1)
    chunk_size = int(chunk_size_match.group(1))
    manifest_max = int(manifest_max_match.group(1)) * 1024 * 1024
    encoded_manifest = base64.b64encode(b"M" * manifest_max).decode("ascii")
    wrapped = []
    for offset in range(0, len(encoded_manifest), chunk_size):
        prefix = "# remote_manifest_base64: " if offset == 0 else "# remote_manifest_base64_cont: "
        line = prefix + encoded_manifest[offset:offset + chunk_size]
        if len(line) >= 4096:
            print("FAIL manifest comment chunk exceeds Nginx's 4 KiB parser line buffer")
            sys.exit(1)
        wrapped.append(line)
    large_manifest_config = root / "nginx-large-manifest.conf"
    large_manifest_config.write_text(
        "worker_processes 1;\nerror_log stderr;\nevents { worker_connections 128; }\nhttp {\n"
        + "\n".join(wrapped) + "\n}\n"
    )
    large_manifest_config.chmod(0o600)
    large_manifest_result = subprocess.run(
        [nginx, "-t", "-c", str(large_manifest_config), "-p", str(root) + "/"],
        capture_output=True, text=True, timeout=30,
        env={"PATH": os.environ.get("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")},
    )
    if large_manifest_result.returncode:
        print("FAIL actual Nginx rejected maximum-size wrapped provenance manifest:\n" + large_manifest_result.stdout[-1000:] + large_manifest_result.stderr[-2000:])
        sys.exit(1)
    print(f"PASS actual Nginx accepted {manifest_max}-byte decoded manifest wrapped into {len(wrapped)} comments (max line {max(map(len, wrapped))} bytes)")

    version = subprocess.run([nginx, "-v"], capture_output=True, text=True, timeout=5)
    print("PASS actual Nginx accepted mixed local + remote mTLS route plus per-host generation probe")
    print("PASS actual Nginx accepted remote-route tombstone probe without a public server block")
    print((version.stderr or version.stdout).strip())
    print("PASS isolated -t only; no live Nginx config, listener or worker was mutated")
