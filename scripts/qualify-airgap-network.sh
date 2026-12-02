#!/usr/bin/env bash
# Runtime qualification for systemd IPAddressDeny/Allow policy.
# Requires a connected staging host so public egress can be demonstrated before
# systemd policy is applied. Existing network outage is not evidence of a deny.
set -euo pipefail

if [[ "$(id -u)" -ne 0 ]]; then
  echo "ERROR: run as root" >&2
  exit 1
fi
for tool in systemd-run curl python3; do
  command -v "$tool" >/dev/null 2>&1 || { echo "ERROR: missing $tool" >&2; exit 1; }
done
[[ -d /run/systemd/system ]] || { echo "ERROR: systemd system manager is not running" >&2; exit 1; }
[[ "$(stat -fc %T /sys/fs/cgroup)" == "cgroup2fs" ]] || {
  echo "ERROR: cgroup v2 is required for this qualification" >&2
  exit 1
}

# Use an explicit public IP and disable proxy variables so the probe exercises
# the service IP filter rather than an inherited HTTP proxy.
if ! curl --noproxy '*' --connect-timeout 3 --max-time 6 -kfsS \
  https://1.1.1.1/cdn-cgi/trace >/dev/null 2>&1; then
  echo "UNQUALIFIED: public egress baseline is unavailable; cannot distinguish a systemd deny from an existing network outage" >&2
  exit 77
fi

work="$(mktemp -d)"
server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then kill "$server_pid" >/dev/null 2>&1 || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

cat > "$work/loopback.py" <<'PY'
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import sys
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/healthz":
            self.send_response(404); self.end_headers(); return
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def log_message(self, *_):
        pass
server = HTTPServer(("127.0.0.1", 0), Handler)
Path(sys.argv[1]).write_text(str(server.server_port))
server.serve_forever()
PY
python3 "$work/loopback.py" "$work/port" >/dev/null 2>&1 &
server_pid=$!
for _ in $(seq 1 50); do [[ -s "$work/port" ]] && break; sleep 0.1; done
[[ -s "$work/port" ]] || { echo "ERROR: loopback test server did not start" >&2; exit 1; }
port="$(cat "$work/port")"

# A successful local request proves the transient unit starts and loopback is
# preserved while IPAddressDeny=any is in effect.
systemd-run --quiet --wait --pipe --collect \
  --property=IPAddressDeny=any \
  --property=IPAddressAllow=localhost \
  /usr/bin/curl --noproxy '*' --fail --silent --show-error \
  "http://127.0.0.1:${port}/healthz" | grep -Fxq ok

# The same process policy must block an otherwise reachable public address.
if systemd-run --quiet --wait --pipe --collect \
  --property=IPAddressDeny=any \
  --property=IPAddressAllow=localhost \
  /usr/bin/curl --noproxy '*' --connect-timeout 3 --max-time 6 -kfsS \
  https://1.1.1.1/cdn-cgi/trace >/dev/null 2>&1; then
  echo "FAIL: systemd IPAddressDeny=any allowed public egress" >&2
  exit 1
fi

echo "PASS: systemd IP filter preserves loopback and blocks a reachable public egress probe"
echo "NOTE: repeat against the production unit drop-ins and the site's private network allowlist"
