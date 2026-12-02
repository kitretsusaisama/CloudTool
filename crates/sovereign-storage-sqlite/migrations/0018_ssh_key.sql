-- 0018_ssh_key.sql
-- V1.0: SSH keypair registry. The control plane generates a
-- fresh Ed25519 keypair per server at `sovereign server add`
-- time; the public key is uploaded to the cloud (or written
-- to authorized_keys on a bare box), the private key stays
-- on the control plane. Join tokens for agent enrollment are
-- signed by these keys.
CREATE TABLE ssh_key (
    id              BLOB PRIMARY KEY,
    label           TEXT NOT NULL UNIQUE,
    public_key      TEXT NOT NULL,
    fingerprint     TEXT NOT NULL UNIQUE,    -- SHA-256 of the public key, base64
    private_key     BLOB NOT NULL,            -- encrypted with the master key
    created_at      INTEGER NOT NULL,
    last_used_at    INTEGER
);

CREATE INDEX idx_ssh_key_fingerprint ON ssh_key(fingerprint);