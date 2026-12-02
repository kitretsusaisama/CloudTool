#!/usr/bin/env python3
"""Optional real Nginx parser smoke using the exact Rust renderer template.

Requires nginx and openssl. Extracts render_remote_route_conf's raw template,
expands its fixed placeholders, creates valid client mTLS credentials, wraps
the snippet in a standalone http{} config, and runs nginx -t. No live Nginx
configuration is read, written, reloaded, or contacted.
"""
from pathlib import Path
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
    print("SKIP P11.28j real Nginx syntax smoke: nginx and/or openssl unavailable")
    sys.exit(0)
template = match.group(1).replace("{{", "{").replace("}}", "}")

with tempfile.TemporaryDirectory(prefix="sovereign-p11-28j-") as directory:
    root = Path(directory)
    ca_key = root / "ca.key"
    ca_cert = root / "ca.pem"
    client_key = root / "client.key"
    client_csr = root / "client.csr"
    client_cert = root / "client.crt"
    ext = root / "client.ext"

    commands = [
        [openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(ca_key),
         "-out", str(ca_cert), "-subj", "/CN=Sovereign P11.28j Test CA", "-days", "2"],
        [openssl, "req", "-newkey", "rsa:2048", "-nodes", "-keyout", str(client_key),
         "-out", str(client_csr), "-subj", "/CN=Sovereign P11.28j Proxy Client"],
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

    config = root / "nginx.conf"
    config.write_text(
        "worker_processes 1;\n"
        "error_log stderr;\n"
        f"pid {root / 'nginx.pid'};\n"
        "events { worker_connections 128; }\n"
        "http {\n" + snippet + "\n}\n"
    )
    config.chmod(0o600)
    result = subprocess.run(
        [nginx, "-t", "-c", str(config), "-p", str(root) + "/"],
        capture_output=True, text=True, timeout=15,
        env={"PATH": os.environ.get("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")},
    )
    if result.returncode:
        print("FAIL actual Nginx rejected renderer candidate:\n" + result.stdout[-1000:] + result.stderr[-2000:])
        sys.exit(1)
    version = subprocess.run([nginx, "-v"], capture_output=True, text=True, timeout=5)
    print("PASS actual Nginx accepted the exact remote renderer template with valid CA/client certificate/key")
    print((version.stderr or version.stdout).strip())
    print("PASS isolated -t only; no live Nginx config, listener or worker was mutated")
