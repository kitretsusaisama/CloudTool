# P11.28g — Private mTLS activation RPC listener and dispatch boundary

**Baseline:** P11.28f authenticated activation protocol, derived from Slice 26

**Status:** Listener and dispatch source implemented; Rust/live TLS qualification pending

**Traffic promotion:** Disabled

## Scope delivered

P11.28g adds `sovereign-proxy-activation-server`, a private-address, one-request-per-connection RPC listener for the authenticated P11.28f activation envelope.

- Accepts only loopback, RFC1918, IPv4 link-local, IPv6 unique-local or IPv6 link-local bind addresses. Unspecified and public addresses are rejected before bind.
- Constructs its own Rustls `ServerConfig` from a supplied `ClientCertVerifier`, server certificate chain and private key. The verifier must both offer client authentication and make it mandatory; optional client authentication is rejected.
- Fixes ALPN to `sovereign-proxy-activation/1` and rejects connections that do not negotiate it.
- Disables server session storage, TLS 1.3 tickets and early data. Every new RPC connection performs a fresh client-certificate handshake rather than relying on a resumed session.
- Caps the certificate chain at 8 entries, 32 KiB per certificate and 128 KiB total. Computes the leaf SHA-256 fingerprint from the exact leaf DER bytes received from Rustls.
- Calls a host-specific `RemoteProxyMtlsPeerIdentityPort` for exact SPIFFE URI SAN extraction, generation-bound enrollment and current revocation checks. It receives the exact certificate chain, computed leaf fingerprint, trust generation and current time. No client-supplied identity or fingerprint is accepted.
- Uses a four-byte big-endian length prefix and one JSON request per TLS connection. Request size is bounded at 64 KiB; the parser has no HTTP headers, keep-alive or arbitrary upstream URL support.
- Bounds concurrent handshakes/dispatch, handshake time, frame read/write time and host dispatch time. Over-capacity connections are rejected by closing the socket.
- Dispatches only `AuthenticatedRemoteProxyActivation`, produced after request shape, exact peer audience, expiry, HMAC and durable SQLite nonce claim validation.
- Validates the typed dispatch result against the authenticated request before serializing the response. Receipt validation covers the exact transaction digest, app/deployment identity, fence, generation, engine and host; terminal journal/receipt phases must agree outside read-only Inspect. Readback validation covers the full target identity. Rejection responses contain fixed error codes, not internal error strings or route configuration.
- Supports monotonic trust-generation replacement. A failed higher-generation replacement leaves TLS suspended; `suspend_tls` does not reset the highest accepted generation. Each in-flight request holds a read lease on its active generation through bounded dispatch, so rotation/suspension linearizes before or after an operation rather than racing it mid-flight.
- Bounds the host identity/revocation resolver, durable nonce claim and TLS shutdown using explicit I/O deadlines; server shutdown cannot drain forever on a stalled resolver, replay store or peer close.
- Adds `RemoteProxyActivationDispatchPort` and a `RemoteProxyCoordinator` implementation mapping Prepare, Inspect, Commit, Readback and Restore into the journal/snapshot-backed coordinator.

## Trust boundaries and remaining integration

The supplied `ClientCertVerifier` must be built with the host's current trust bundle and client-auth EKU policy. P11.28h now supplies `RegistryBackedRemoteProxyMtlsPeerIdentityResolver`, which parses exactly one SPIFFE URI SAN from leaf DER, recomputes the leaf fingerprint, and checks generation-bound enrollment plus current revocation on every new connection. The concrete CA issuer, trust-bundle distribution and `ClientCertVerifier` composition remain deliberately external; this source does not invent a CA or claim Slice 33 integration.

The 28f archive available in this session is Slice 26-derived. The separately reported Slice 33/P11.27b gateway source is not present. P11.28h adds a SQLite-backed enrollment/revocation registry and concrete resolver locally, but the listener is not wired to Slice 33's claimed CA generation, certificate issuer, workload gateway or operator control plane. No compatibility with that unavailable implementation is assumed.

The coordinator dispatch implementation uses the existing `RemoteProxyHostControllerPort`; neither Caddy nor Nginx currently implements `RemoteProxyLifecyclePort` or `RemoteProxyHostControllerPort`. The local `ProxyPort::apply_candidate` implementations are not treated as remote prepare/commit adapters. Concrete engine controllers, durable engine-side operation records, host-key provider, Caddy/Nginx mutations, independent running-worker readback and restoration remain pending.

The listener is one RPC per TLS connection and disables TLS resumption to avoid reusing stale client authentication state. The key provider is `ProtectedFileActivationKeyProvider`: it encrypts active/previous 256-bit HMAC keys through the injected `SecretsPort`, uses private service-owned files and bounded cross-process locking, and keeps bounded key-ID tombstones to prevent identifier reuse. The composition root must inject this provider and a production `SecretsPort`; no key material is silently generated or stored in plaintext. Revocation races between the identity check and a host effect still require the host controller to re-resolve current policy immediately before mutation.

## Validation boundary

Source-level verifier checks cover private-bind policy, mandatory client auth, ALPN, TLS resumption disablement, certificate-chain bounds, fingerprint derivation, trust-generation handoff/leases, frame limits, concurrency and timeouts, authenticated dispatch ordering and full transaction-bound result validation. The Rust source also includes unit tests for address scope and configuration limits. The activation-server manifest declares every directly used crate, including `uuid`, `libc`, `zeroize` and test-only `tempfile`, and its package dependency closure is recorded in the lockfile. SQLite migration 0056 adds immutable certificate enrollment and one-way revocation records with audit events. The keyring format is schema version 2; key-ID tombstones are capped at 512 and rotation fails closed at capacity.

Rust compilation, formatting, tests and Clippy are not qualified in this environment because `cargo`, `rustc` and `rustfmt` are absent. No live OpenSSL/Rustls handshake, client-certificate rejection, revocation, CA-generation rotation, network dispatch, Caddy/Nginx mutation or rollback test is claimed. Public proxy promotion remains disabled.

## Next work

1. Merge the actual Slice 33/P11.27b gateway source and reconcile its CA generation, certificate enrollment and revocation model with the new local registry/resolver.
2. Inject a production `SecretsPort` and `ProtectedFileActivationKeyProvider` into the real host composition root; provision and rotate trust bundles through the actual CA lifecycle.
3. Implement concrete Caddy/Nginx `RemoteProxyHostControllerPort` implementations with durable operation state and independent worker readback.
4. Execute Rust fmt/check/test/Clippy and multi-host TLS/revocation/replay/failure-injection tests on Linux.
