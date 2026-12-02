# P11.28k — Durable host controller and Caddy engine adapter

P11.28k adds the first concrete host-controller composition for the remote
proxy transaction path. It is a source increment against the P11.28j / Slice 26
baseline; it is not an integrated Slice 33 gateway release.

## Durable host controller

The new `sovereign-proxy-host-controller` crate implements
`RemoteProxyHostControllerPort` over the host's `RemoteProxyJournalPort`,
encrypted `SnapshotStore`, and engine-specific `RemoteProxyEnginePort`.

The controller:

1. validates the complete immutable transaction and selected engine;
2. records host intent and claims a fenced journal lease before host mutation;
3. captures bounded prior engine configuration and checks its generation;
4. runs engine-specific candidate preflight and binds it to the exact active
   configuration digest;
5. persists and verifies the encrypted rollback snapshot before the journal
   can acknowledge `Prepared`;
6. verifies that snapshot again before commit;
7. reconciles ambiguous commit outcomes through engine readback before it may
   issue another mutation;
8. writes `Committed` only after exact route/generation observation; and
9. restores only from the immutable prior snapshot with an expected-generation
   compare-and-swap, then checks exact previous route presence/digest.

The host journal and snapshot directory are host-local. This crate does not
allow the same host journal/snapshot store to be treated as a shared fleet
journal. Control-plane and host-local journals remain separate durability
boundaries and must be reconciled using the authenticated activation protocol.

## Engine port

`RemoteProxyEnginePort` is the engine mutation boundary. Its methods are
identity-bound to the complete `RemoteProxyTransaction`; snapshots use
`Zeroizing<Vec<u8>>` with redacted diagnostics. Implementations must perform
cross-process serialization, generation compare-and-swap, atomic publication,
reload and active-worker readback. A missing engine implementation is a hard
failure: no fallback to ordinary single-route APIs is permitted.

### Caddy

`CaddyProxy` now implements the engine port. It:

- captures the full bounded `/config/` JSON and records exact route state;
- distinguishes the local route-reconciler generation marker from the new
  remote-proxy generation marker;
- binds remote marker digest to the exact active `srv0.routes` JSON array and
  rejects a changed array under an unchanged marker;
- reruns full candidate syntax preflight immediately before commit and binds
  the preflight's active-config digest to the exact root ETag read for the
  conditional PATCH;
- uses the admin API's conditional mutation and confirms the complete route
  and generation by reading the active config again;
- attests that the admin-socket owner process remains the same before/after
  mutations and readback; and
- restores the exact prior `srv0` object only when the active server still
  equals the exact candidate-derived server, then verifies the prior route or
  its prior absence under a new restore generation.

The candidate builder intentionally rejects any pre-existing route that
conflicts with the requested host, including wildcard and unparsed host
selectors. Remote same-host route replacement is not supported in this slice.
The Caddy generation marker is remote-specific so it cannot be confused with
the local desired-route generation digest. Local reconciler mutations fail
closed after remote ownership is claimed rather than silently overwriting it.

Caddy's readback is an active Admin API configuration read, not an external
synthetic traffic probe. An independent external probe remains a production
acceptance requirement.

### Nginx

Nginx candidate syntax preflight remains implemented, including a real
`nginx -t` smoke test from P11.28j. `NginxProxy` does **not** yet implement
`RemoteProxyEnginePort`. The current generated `vhosts.conf` model stores local
`DesiredRoute` values and has no durable typed representation for mixed local
and remote mTLS routes. Appending an opaque remote snippet without changing
that model would make later local reconciliations silently drop or misinterpret
remote routes. raw text appending is intentionally not used; this path remains explicitly
disabled rather than implemented as unsafe text surgery.

## Recovery and failure semantics

- A failed or ambiguous snapshot/journal write retains the blob for recovery;
  it is not garbage-collected speculatively.
- An ambiguous Caddy PATCH is reconciled through the active generation marker
  and exact candidate route before another mutation is allowed.
- ETag mismatch, process identity change, marker/digest mismatch, or any
  out-of-band config change fails closed and requires inspection.
- The current journal keeps terminal receipts immutable. A later post-commit
  compensation is a distinct transaction and is not implemented by this slice.
- Public route promotion stays disabled until both engines, the gateway, and
  the full qualification matrix are integrated.

## Qualification boundary

The focused source verifier and inherited P09–P11 static/SQLite checks are
available in `scripts/verify-runtime-p11-28k.py` and
`scripts/verify-runtime-p11.sh`. Cargo metadata and lockfile are checked as
TOML. Rust compilation, unit tests, rustfmt and Clippy cannot run in the current
environment because `cargo`, `rustc`, `rustfmt` and `clippy-driver` are not
installed. Caddy is not installed here, so no live Caddy Admin API mutation or
readback test is claimed. Nginx parser smoke continues to validate only the
candidate renderer, not the remote lifecycle.

The source remains derived from Slice 26/P11.28j. The separately reported
Slice 33/P11.27b host gateway source was not supplied and is not merged here.
