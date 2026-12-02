# P11.28h — Enrolled proxy peer identity and protected activation key lifecycle

**Baseline:** P11.28g, derived from Slice 26

**Status:** Registry/resolver and protected keyring source implemented; host composition and runtime qualification pending

**Traffic promotion:** Disabled

## Delivered

### Certificate identity and revocation

- Add `RemoteProxyPeerCertificateRecord` and `RemoteProxyPeerCertificateRegistryPort` to the core ports.
- Add SQLite migration `0056_remote_proxy_peer_certificate_registry.sql` with lowercase SHA-256 fingerprint validation, exact `server_id`, trust generation, validity interval, creation timestamp and one-way revocation timestamp.
- Make certificate identity fields immutable, prohibit deletion, and make revocation irreversible at the database boundary.
- Enrollment checks the host is exactly `healthy`, uses a transaction, and appends an audit event. Exact idempotent enrollment is accepted; fingerprint reassignment, changed metadata or re-enrollment after revocation is rejected.
- Registry reads re-check the current server status. A host that becomes `unreachable`, `draining`, `drained` or `removed` cannot authenticate from a stale certificate row.
- Add `RegistryBackedRemoteProxyMtlsPeerIdentityResolver`. It recomputes SHA-256 from the leaf DER, extracts one URI GeneralName from the X.509 subjectAltName extension using a bounded DER parser, requires `spiffe://sovereign/proxy/<server-uuid>`, and checks the exact enrolled fingerprint, host, active trust generation, validity and revocation state.
- Rustls remains responsible for issuer/chain signature validation, certificate time validity and client-auth EKU. The host composition must supply a mandatory `ClientCertVerifier` with the current CA trust material.

### Host activation HMAC key lifecycle

- Add `RemoteProxyActivationKeyMaterial` and `RemoteProxyActivationKeyProviderPort` to the core. Activation envelopes carry a key ID covered by the HMAC signing frame; inbound verification resolves that exact key ID.
- Add `ProtectedFileActivationKeyProvider`, backed by the existing injected `SecretsPort`. No new master key, CA issuer or KMS behavior is invented.
- The keyring contains `SecretsPort` ciphertext only. The directory must be service-owned mode `0700`; key and lock files must be service-owned regular files, mode `0600`, single-link and opened with `O_NOFOLLOW`.
- Mutations use a bounded cross-process `flock`, temporary exclusive file creation, file `fsync`, atomic rename, parent-directory `fsync`, and authenticated `SecretsPort` decrypt/readback before success.
- Keyring schema v2 stores one active key and at most seven previous keys, with a previous-key acceptance overlap from 150 to 600 seconds. The 150-second minimum covers the protocol's 120-second maximum TTL plus 30-second permitted future clock skew.
- A persistent append-only list of at most 512 key IDs prevents re-use after a previous key expires and is pruned from the live verification set. At the bound, key rotation fails closed and requires a separately reviewed keyring migration.
- Key bytes are held in zeroizing buffers. `Debug` does not reveal HMAC key bytes.

## Integration requirements not completed

- The host composition root must construct a production `SecretsPort`, initialize the protected keyring, construct `RemoteProxyActivationAuthenticator::with_key_provider`, and inject it into the listener. This increment supplies the reusable implementation, not a running daemon composition.
- The actual CA issuer, CA trust-bundle generation, certificate issuance/renewal and `ClientCertVerifier` implementation are not present in the Slice 26 baseline. The resolver is registry-backed but does not invent or issue certificates.
- Slice 33/P11.27b's claimed workload gateway and its CA/revocation/control-plane sources were not supplied. No Slice 33 integration or compatibility claim is made.
- Neither Caddy nor Nginx implements `RemoteProxyHostControllerPort`/`RemoteProxyLifecyclePort`. No remote proxy mutation, activation receipt from a live proxy or independent running-worker readback is delivered.
- The keyring uses Unix/Linux filesystem primitives (`flock`, `O_NOFOLLOW`, UID/mode/link-count checks). Live filesystem crash/permission races, mTLS, TLS trust rotation and proxy mutation still require Linux runtime qualification.
- Previous-key overlap uses Unix wall-clock `now_unix`; hosts must have monitored, stable time. A wall-clock rollback can extend the practical overlap and must be covered by the host time-synchronization/clock-health policy.
- The 512-ID tombstone ceiling is intentional. At exhaustion, rotation stops rather than forgetting retired identifiers.

## Validation boundary

Python source contracts and executable SQLite migration checks are recorded in the P11.28h focused verifier and full P09–P11 validation log. Rust unit tests have been added for keyring lifecycle, tombstone non-reuse, protected-file rejection, certificate DER parsing, exact registry/SPIFFE/fingerprint/generation matching and revocation. They are authored but not executed in this environment because `cargo`, `rustc`, `rustfmt` and `clippy-driver` are absent.

No Rust compilation, formatting, unit-test, Clippy, live Rustls handshake or multi-host runtime result is claimed. Public proxy promotion remains disabled.
