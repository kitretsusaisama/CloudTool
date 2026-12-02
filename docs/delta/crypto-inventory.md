# Crypto Primitive Inventory (Delta Grade Phase 0, item 5)

> **Status: factual inventory of the primitives actually in the tree as of
> commit `c39c77a`/`7431652`.** Every claim is cited to a file and verified
> against `cargo tree`. This is a *documented baseline* so the FIPS 140-3 /
> post-quantum migration can be planned against reality rather than against the
> design sketches in `docs/delta/ci/`. Nothing here changes runtime behaviour.

## 1. Primitives in use

| Purpose | Primitive | Crate / version | Where | Notes |
| --- | --- | --- | --- | --- |
| Password hashing | **Argon2id** v0x13, m=64 MiB, t=3, p=1 | `argon2 0.5.3` | `sovereign-auth/src/password.rs:9,17` | PHC string output, random 16-byte salt (`OsRng`). Params match OWASP 2024 floor. |
| Master-key wrap KDF | **Argon2id** v0x13, m=64 MiB, t=3, p=1 | `argon2 0.5.3` | `sovereign-secrets-age/src/wrapped.rs:55-62,201` | Same params as passwords by design. |
| Master-key wrap AEAD | **XChaCha20-Poly1305**, 24-byte nonce, AAD=`MAGIC` | `chacha20poly1305 0.10.1` | `wrapped.rs:90-99` | Derived key zeroized after use (`wrapped.rs:100`). |
| Secret storage | **age (X25519 recipients)** | `age 0.11.3`, `curve25519-dalek 4.1.3` | `sovereign-secrets-age/src/lib.rs:39,41,195` | File encryption for stored secrets / master key. |
| age passphrase KDF | **scrypt** | `scrypt 0.11.0` | transitive via `age` | Used only for passphrase-based age identities. |
| API-token hashing | **SHA-256** | `sha2 0.10.9` | `sovereign-auth/src/token.rs:18` | 32 random bytes (`OsRng`), base64url, stored as hex SHA-256. |
| Token compare | constant-time eq | `subtle 2.x` | `token.rs:30` | `ct_eq`; the early length check is safe (length is public). |
| Artifact / archive / config-integrity hashes | **SHA-256** | `sha2 0.10.9` | `sovereign-pack/{checksum,archive}.rs`, `sovereign-systemd/src/adapters/*`, `sovereign-core/src/ports/update.rs:85`, `sovereign/src/webhook.rs:23` | Checksums, drift detection, update verification. |
| TLS | **rustls 0.23.45**, crypto provider **ring 0.17.14** | `rustls`, `ring` | via `reqwest`/`hyper-rustls`/`bollard` | **Not FIPS-validated.** See §2. |
| Secret zeroization | `zeroize 1.x`, `secrecy 0.10` | — | `sovereign-cloud`, `wrapped.rs` | `SecretString`/`Secret<T>` for keys & passphrases. |

### Post-quantum: **none present**
`cargo tree` and `git grep` for `ml-kem`/`ml-dsa`/`kyber`/`dilithium`/`pqc` return
**no hits in any `Cargo.toml` or `.rs`**. The only PQC references are prose in
`docs/delta/formal-verification/*.rs` (design sketches, not compiled). The
system's crypto is entirely classical.

## 2. Gap analysis vs. the Delta Grade FIPS/PQC goal

### 2a. FIPS 140-3 — **not achievable today; requires a real migration**
The plan named `aws-lc-rs` (FIPS 140-3 validated) as the TLS/validation provider.
Reality:
- **`aws-lc-rs` is not in the dependency tree at all.** TLS is `rustls 0.23.45`
  backed by **`ring 0.17.14`** (`cargo tree -i ring` → `rustls`). `ring` is not a
  FIPS-validated module.
- **Argon2id is `argon2` (RustCrypto)**, not a validated module. Password and
  master-key KDFs would need a validated KDF path for a FIPS claim.
- **SHA-256** via `sha2` (RustCrypto) likewise.

A FIPS 140-3 claim therefore means, at minimum:
1. Swap the rustls provider from `ring` → `aws-lc-rs` (or `aws-lc-rs` FIPS build)
   and re-run the whole live stack (mTLS, Docker via `bollard`, chatops egress).
2. Route password/master-key KDF, SHA-256, and any HMAC through the validated
   module — or scope the FIPS claim to *only* the TLS boundary and document the
   rest as non-validated (a legitimate, cheaper posture; must be stated in the
   evidence pack).
3. Re-verify `age`: `age` uses its own crypto (X25519/scrypt/ChaCha20-Poly1305),
   so a FIPS-scoped build either excludes age-encrypted blobs from the claim or
   replaces them.

This is an engineering program, **not** a dependency-list edit. Earlier attempts
to express it as a `Cargo.toml` change broke the build (see `docs/delta/README.md`).

### 2b. Post-quantum hybrid — **not present; greenfield**
- Key establishment is age **X25519** (classical). A hybrid X25519+ML-KEM-768
  path would require either `age`'s (non-existent) hybrid support or a bespoke
  KEM-wrapper layer above `age` — a design decision, not a crate swap.
- Signatures: the audit chain and token signing are classical (Ed25519 where
  present via `age`; SHA-256 elsewhere). ML-DSA-65 hybrid signing is greenfield.

### 2c. What is already strong (preserve during migration)
- Argon2id parameters are OWASP-aligned (64 MiB / t=3 / p=1), used consistently
  for both passwords and the master key.
- XChaCha20-Poly1305 with 192-bit nonces and AAD, key zeroized after use.
- Constant-time comparison for token verification (`subtle::ct_eq`).
- Secrets held in `SecretString`/`Secret<T>` so they are never logged.
- `age` for at-rest secret file encryption (audited, widely used).

## 3. Recommended sequence (revised, grounded)
1. **Decide the FIPS scope first** — TLS-boundary-only vs. full-stack. This
   determines whether `aws-lc-rs` replaces `ring` alone or also gates the KDFs.
   (Owner decision; see the two postures in §2a.)
2. **Prove `aws-lc-rs` as the rustls provider on the live stack** behind a
   build feature, keeping the suite green — a real, testable change, unlike the
   reverted dependency-list edit.
3. **PQC: keep classical; design the hybrid layer separately.** Do not block
   FIPS work on PQC. Record the intent (hybrid KEM for transport, ML-DSA for
   audit-chain signatures) as a design doc until a hybrid age/KEM wrapper is
   prototyped against the real toolchain.
