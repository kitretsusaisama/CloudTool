# P11.28i — Production CA trust and host composition

## Delivered source increment

P11.28i extends the available P11.28h/Slice 26-derived source. It does not
claim integration with the separately reported Slice 33/P11.27b gateway,
which was not present in the supplied baseline.

### 1. CA/CRL trust construction

`RemoteProxyActivationTrustBundle` now contains a bounded, explicit DER root
set, CRL set and server certificate chain. It does not carry a plaintext TLS
private key. The trust builder:

- Requires at least one root CA and at least one CRL.
- Bounds root count to 32, CRL count to 32, each root to 64 KiB, each CRL to
  512 KiB, and the combined CA+CRL bytes to 2 MiB.
- Rejects duplicate DER objects and computes an order-independent,
  domain-separated SHA-256 digest over the roots and CRLs.
- Builds a Rustls `WebPkiClientVerifier` from the explicit `RootCertStore` and
  CRLs. Client authentication is mandatory; unknown revocation status remains
  a hard failure, revocation is checked for each non-root certificate in the
  verified chain, and CRL `nextUpdate` expiry is enforced.
- Rejects empty, malformed, duplicate, oversized and generation-zero inputs.

Rustls' CRL builder documents that its default is to check the complete chain
(excluding the trust anchor), reject unknown revocation status, and ignore
`nextUpdate` expiry unless `enforce_revocation_expiration()` is selected. This
implementation explicitly selects expiration enforcement and does not opt into
unknown-status or anonymous-client allowances.

### 2. Encrypted server TLS private-key loading

The production composition no longer accepts an already-decoded private key
inside the trust bundle. It requires a typed `SecretId` and loads the matching
secret using `StoragePort::get_secret`. The secret must:

- Have the exact key name
  `sovereign.proxy.activation.server_private_key`.
- Be in `Active` state.
- Have a non-empty ciphertext no larger than 256 KiB.
- Decrypt through the injected host `SecretsPort` to a bounded DER private key
  no larger than 64 KiB.

Decrypted bytes are immediately held in a `Zeroizing<Vec<u8>>`; only DER
PKCS#1, PKCS#8 or SEC1 key encodings accepted by Rustls PKI types are passed to
the TLS builder. The composition reload path fetches the key from encrypted
storage again, so a coordinated secret/certificate rotation can provide a new
matching pair. No plaintext key is persisted by this crate.

The activation HMAC key remains separate: it uses
`ProtectedFileActivationKeyProvider`, which stores only `SecretsPort`
ciphertext in its private keyring.

### 3. Durable trust generation

Core now exposes `RemoteProxyTrustGenerationPort`, implemented by
`SqliteState`. Migration `0057_remote_proxy_trust_generation.sql` creates a strict,
server-scoped table: each healthy Sovereign host owns an independent trust
high-water mark. The `server_id` primary key is a foreign key to the exact host.
The schema:

- Binds a positive trust generation to the exact canonical CA/CRL digest per server.
- Requires strictly increasing generation on update for that server.
- Rejects decreasing activation timestamps.
- Prevents changing the owning server ID or deleting a row.
- Allows different hosts in a shared control-plane database to rotate independently.

Bootstrap and compare-and-swap advancement are transactional and append audit
events. On process startup, configured trust material must match the persisted
generation and digest. Reusing a generation with a different CA/CRL set or
loading an older generation is rejected.

TLS material is completely built and the server certificate/private-key match
is validated before the durable trust generation advances. On replacement,
the durable compare-and-swap commits before the new TLS acceptor is swapped
under a single write lease. A failed candidate TLS build therefore does not
consume a trust generation, and there is no accept window between in-memory
trust-generation update and acceptor replacement. The same CA/CRL generation
may rotate the server leaf certificate/key if the CA/CRL digest is unchanged.

### 4. Test fixtures and source verification

The server crate includes test-only DER fixtures for a self-signed CA, its CRL
and a PKCS#8 private key. The CA has critical `CA:TRUE` and certificate/CRL
signing usage. The CRL signature is verified with OpenSSL and its `nextUpdate`
is intentionally set to 2049 so an ordinary future CI run does not inherit a
short 30-day test fixture lifetime. No production private key is included.

`scripts/verify-runtime-p11-28i.py` executes migration 0057 against SQLite and
checks host scoping, foreign-key ownership, digest, monotonicity, timestamp and deletion constraints.
It also validates the DER fixtures with OpenSSL and checks the source contracts
for trust construction, secret loading, composition, generation CAS and
constructor visibility.

## Qualification limits and remaining work

- The Rust toolchain is absent in the supplied environment. `cargo fmt`,
  `cargo check`, Rust unit tests and Clippy are not qualified by the Python,
  SQLite or OpenSSL checks.
- No compiled Rustls TLS handshake, live certificate-chain/revocation test,
  key-vault integration or production secret rotation test was executed.
- The per-server SQLite trust-generation high-water mark survives normal process restarts,
  but it is **not** resistant to restoring an older database snapshot. A
  privileged rollback of the database can roll the value back too. Environments
  needing restore/fork resistance must pin the generation in an independently
  protected remote authority or hardware monotonic counter. That external
  anchor is not implemented here.
- The caller must inject production implementations of `StoragePort`,
  `SecretsPort`, the replay ledger, certificate registry and dispatcher. This
  composition does not create a production CA issuer or HSM/KMS.
- Caddy and Nginx still do not implement the remote host-controller lifecycle
  (`prepare`, `inspect`, `commit`, independent readback and restore). The
  P11.28 transaction coordinator therefore has no concrete engine adapter to
  activate.
- The source archive is P11.28h/Slice 26-derived. Slice 33/P11.27b source was
  not supplied, so no integration with its host-side workload gateway is
  claimed.

**Status:** P11.28i trust and host-composition source increment delivered.
P11.28 remains incomplete. P11 remains incomplete. Public proxy promotion
must remain disabled until the Slice 33 gateway is integrated, engine adapters
are implemented, and Rust/live multi-host qualification passes.
