# P11.28l — Typed Nginx mixed routes and remote engine controller

P11.28l closes the unsafe ownership gap identified in P11.28k. Nginx's
Sovereign-managed `vhosts.conf` is a whole-file generated artifact; appending an
opaque remote snippet would have caused the next local desired-route
reconciliation to delete or misinterpret the remote route. This increment
introduces one canonical typed local/remote model and implements
`RemoteProxyEnginePort` for `NginxProxy`.

This is a source increment against the exact P11.28k / Slice 26-derived
baseline. It is not an integrated Slice 33 gateway release. This increment
does not enable public traffic promotion.

## Typed mixed-route configuration

`NginxRemoteRouteManifest` is serialized into the Sovereign provenance header
as bounded base64 JSON. Each strict `NginxRemoteRouteRecord` binds the complete
validated `RemoteProxyTransaction`, a per-host active generation and a
`route_present` flag. Unknown fields, duplicate host records, non-Nginx
transactions, invalid transaction digests, duplicate identities, invalid
generations and cross-owner hostname conflicts are rejected.

The canonical renderer now receives both local `DesiredRoute` values and
remote route records. It renders local routes and the exact validated remote
mTLS snippet into the same generated file, emits the worker probes, then
computes one content digest over the complete route/probe body. A local
reconciliation parses the typed manifest and passes all remote records back
to the renderer; it cannot silently discard a remote route.

Limits are explicit: no more than 2,048 remote records, a 2 MiB serialized
manifest, a 128 KiB remote candidate snippet and a 16 MiB complete managed
configuration. Tombstones remain in the manifest and probe, but do not emit a
public `server` block.

Old generated files without the typed remote manifest remain readable for
local reconciliation. Remote activation fails closed until a local desired
route reconciliation upgrades the file to the canonical manifest format.

## Per-host worker readback

A separate listener on `127.0.0.1:20191` exposes an exact location keyed by the
full lowercase SHA-256 digest of the canonical hostname. The location reports
the remote route generation, presence bit and candidate digest (or `null` for
a tombstone). The default location returns 404. The listener is reserved from
application upstream use and must be owned by the exact attested Nginx
executable through the existing Linux `/proc` socket-inode check.

The reader bounds the HTTP response, requires strict content length and JSON
content type, rejects transfer encoding and repeated framing headers, and
checks the listener identity before and after the request. `verify_remote_probe_record`
compares the loaded-worker value with the exact typed manifest record.

## `RemoteProxyEnginePort` implementation

`NginxProxy` now implements:

- `capture_remote_route_state`: validates the engine and transaction, proves
the local loaded config generation, checks the target per-host probe, and
returns the bounded full configuration in a zeroizing snapshot together with
prior per-host generation/presence/digest.
- `preflight_remote_route`: verifies installed mTLS identity material,
certificate/key fingerprints, target host ownership and the expected prior
per-host generation-CAS; then runs the exact generated candidate through Nginx
`-t` in a private standalone `http {}` file without changing the live config.
- `commit_remote_route_generation`: rechecks the active config digest after
preflight, takes the cross-process mutation lock, applies a per-host generation-CAS, modifies only the target record in the typed manifest, increments the
separate whole-file generation, validates the complete config, atomically
publishes it, reloads Nginx and checks both the whole-file loaded-worker probe
and target per-host route probe.
- `readback_remote_route_generation`: compares the typed on-disk manifest with
the actual loopback worker response; absence and tombstone are distinct.
- `restore_remote_route_generation`: validates the expected active generation,
parses the journal-bound prior full-file snapshot, preserves current unrelated
local and remote routes, restores only the target host's prior route state
under a newer generation, and verifies the per-host worker response. If the
prior route was absent, it emits a new-generation tombstone rather than
returning an ambiguous 404.

The Nginx mutation lock serializes the full read/validate/publish/reload
sequence across cooperating Sovereign processes. Candidate publication uses a
private same-directory file, `nginx -t`, atomic rename, directory fsync,
graceful reload and loaded-worker generation readback.

## Validation and qualification boundary

The focused `scripts/verify-runtime-p11-28l.py` gate checks the typed model,
provenance, bounds, renderer, canonical parser, engine-port methods, generation
CAS, tombstone semantics, lockfile and runner wiring. Rust tests were added for
mixed local/remote round-tripping, local reconciliation preservation,
full-length probe token consistency, tombstones and exact/wildcard ownership
conflicts.

The optional `scripts/verify-runtime-p11-28l-nginx-runtime.py` extracts the
actual raw remote route template from the Rust renderer, supplies valid
OpenSSL-generated client mTLS fixtures, composes representative mixed local,
remote and loopback-probe configurations, and runs the installed Nginx parser.
It also tests the full 2 MiB decoded manifest bound wrapped into 3,000-byte
comment chunks, guarding against Nginx's configuration-line parser limit.
This is an isolated `nginx -t` syntax smoke; it does not execute Rust rendering,
start workers, mutate a live host or prove external traffic.

`cargo`, `rustc`, `rustfmt` and `clippy-driver` are unavailable in the current
environment. Rust compilation, unit tests, formatting and Clippy therefore
remain unverified. No live Nginx engine mutation test is claimed. Production
acceptance still requires the Rust toolchain, a disposable Linux Nginx host,
worker/process/socket attestation tests, crash injection around publish/reload,
concurrent local/remote mutations, real authenticated gateway transport and
external synthetic traffic probes.

## Explicitly not implemented

- Post-terminal compensation is a distinct durable transaction and remains
  pending; the current terminal journal receipts remain immutable.
- Production multi-host failure-injection and fleet reconciliation are not
  qualified.
- The separately reported Slice 33/P11.27b mTLS gateway source was not
  supplied and is not merged. This source baseline remains Slice 26-derived.
- Public proxy promotion remains disabled.
