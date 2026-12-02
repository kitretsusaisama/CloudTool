# P11.28f — Authenticated Remote Proxy Activation Protocol

**Baseline:** P11.28e journal-backed coordinator, Slice 26-derived archive

**Status:** Protocol and replay-ledger source increment; mTLS transport and engine activation remain pending

**Traffic promotion:** Disabled

## Scope

P11.28f adds a typed, peer-bound activation envelope and a durable replay ledger. It does not add a TLS listener, certificate issuer/verifier, Caddy/Nginx host-controller implementation, or public traffic activation. The mTLS acceptor must produce the verified peer evidence; the protocol layer refuses a request whose SPIFFE URI does not exactly identify the target server's proxy principal.

## Request envelope

Each request carries:

- protocol schema version `1`;
- random request UUID and one-time nonce UUID;
- issued-at and expiry Unix timestamps;
- one action: `prepare`, `inspect`, `commit`, `readback`, or `restore`;
- the complete validated `RemoteProxyTransaction`;
- `restore_generation` only for restore, and strictly greater than the candidate generation.

The envelope denies unknown fields. The transaction is revalidated on receipt; the recipient does not trust a sender's cached request digest or action-specific assumptions. The TTL is bounded to 5–120 seconds, with receiver clock skew bounded to 0–30 seconds. Clock skew is tolerated only on the not-before boundary; expiry is strict so the replay ledger can never prune a nonce while that envelope is still acceptable.

## Peer and message authentication

The `RemoteProxyVerifiedPeer` value is intended to be constructed only by the mTLS acceptor after certificate-chain, client-auth EKU, validity, trust-generation, revocation and exact SPIFFE URI checks. The required SPIFFE identity is `spiffe://sovereign/proxy/<server-uuid>` and the leaf certificate SHA-256 fingerprint is validated as lowercase hex.

HMAC-SHA-256 covers a domain-separated canonical frame containing both the request and the peer SPIFFE identity plus leaf certificate fingerprint. This binds a captured envelope to the intended TLS principal. HMAC key bytes are held in `Zeroizing<[u8; 32]>`; the key must come from a protected host identity/key-management provider.

**HMAC is defense-in-depth, not a substitute for mTLS.** The current Slice 26-derived source does not contain the reported Slice 33 gateway's mTLS listener, so no actual TLS session binding, certificate-chain validation, rotation/revocation check or transport handler is claimed here. A production listener must construct peer evidence from the verified TLS connection and must never accept peer identity/fingerprint fields from the request body.

## Replay prevention

`RemoteProxyActivationReplayPort` requires an atomic single-use claim keyed by `(leaf_certificate_sha256, nonce)`. `SqliteState` implements it using migration `0055_remote_proxy_activation_replay.sql`:

1. begin a SQLite write transaction;
2. remove this exact expired certificate/nonce pair, if one exists;
3. reclaim at most 256 other expired rows using the expiry index;
4. insert the new certificate/nonce pair with `ON CONFLICT DO NOTHING`;
5. return true only when one row was inserted;
6. commit before dispatch.

The expiry index bounds retention work, the nonce must be exactly 16 bytes, certificate digests must be lowercase SHA-256, and nonce rows cannot be updated. Expired rows can be deleted by the claim transaction. A unique constraint provides the cross-process race boundary.

The caller receives `AuthenticatedRemoteProxyActivation` only after request validation, audience binding, time-window validation, MAC verification and durable nonce consumption. Dispatch code must accept this authenticated wrapper rather than the network envelope.

## Adversarial tests authored

Core unit tests cover peer-bound signing, duplicate nonce rejection, altered action/MAC rejection, wrong peer rejection and expiry rejection before nonce consumption. SQLite tests cover single-use nonce semantics, per-certificate namespace separation, expiry pruning, malformed claims and concurrent claims against independent database pools.

The Rust tests are authored but not executed in this environment because `cargo`, `rustc` and `rustfmt` are unavailable. The Python verifier executes migration 0055 against SQLite and tests its database constraints, but it does not replace Rust or live mTLS qualification.

## Remaining before production use

- Integrate the verified peer evidence with the actual P11.27b/Slice 33 TLS acceptor; the Slice 33 source archive has not been supplied in this session.
- Add a protected per-host activation HMAC key provider with rotation and revocation semantics.
- Implement a TLS server and bounded endpoint dispatch for the five actions.
- Implement concrete Caddy and Nginx host-controller adapters with durable operation state, engine mutation, independent active-worker readback and generation-CAS restoration.
- Add certificate rotation/revocation race tests, replay races across processes, network partitions, timeout/ambiguous-effect reconciliation and Linux runtime qualification.

No remote traffic promotion is enabled by this increment.
