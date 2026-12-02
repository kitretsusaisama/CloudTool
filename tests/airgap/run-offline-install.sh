#!/usr/bin/env bash
set -euo pipefail
cd /kit
openssl pkeyutl -verify -pubin -inkey /key/release-public.pem \
  -rawin -in install-offline.sh -sigfile install-offline.sh.sig
bash ./install-offline.sh \
  --public-key /key/release-public.pem \
  --destdir /stage
test -x /stage/usr/bin/sovereign
test -x /stage/usr/lib/sovereign/bin/caddy
test -f /stage/usr/share/doc/sovereign/air-gapped-install.md
test -f /stage/usr/share/doc/sovereign/docs/README.md
