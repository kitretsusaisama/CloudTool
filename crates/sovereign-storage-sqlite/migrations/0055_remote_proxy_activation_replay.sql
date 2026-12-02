-- P11.28f: durable one-time nonce ledger for authenticated proxy activation requests.
-- Each verified mTLS certificate gets an independent nonce namespace.
-- Expired rows are pruned transactionally when a new nonce is consumed.

CREATE TABLE remote_proxy_activation_nonce (
    certificate_sha256 TEXT NOT NULL CHECK (
        length(certificate_sha256) = 64
        AND certificate_sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    nonce BLOB NOT NULL CHECK (length(nonce) = 16),
    expires_at INTEGER NOT NULL CHECK (expires_at > 0),
    created_at INTEGER NOT NULL CHECK (created_at > 0),
    CHECK (expires_at > created_at),
    PRIMARY KEY (certificate_sha256, nonce)
) WITHOUT ROWID;

CREATE INDEX idx_remote_proxy_activation_nonce_expiry
    ON remote_proxy_activation_nonce(expires_at);

CREATE TRIGGER remote_proxy_activation_nonce_no_update
BEFORE UPDATE ON remote_proxy_activation_nonce
BEGIN
    SELECT RAISE(ABORT, 'remote proxy activation nonces are immutable');
END;
