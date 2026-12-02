-- P11.28h: generation-bound enrollment and revocation for proxy mTLS leafs.
-- Chain validation remains in Rustls; this table binds the verified leaf
-- fingerprint to one Sovereign server identity and trust generation.

CREATE TABLE remote_proxy_peer_certificate (
    certificate_sha256 TEXT PRIMARY KEY CHECK (
        length(certificate_sha256) = 64
        AND certificate_sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    server_id BLOB NOT NULL REFERENCES server(id) ON DELETE RESTRICT
        CHECK (length(server_id) = 16),
    trust_generation INTEGER NOT NULL CHECK (trust_generation > 0),
    not_before INTEGER NOT NULL CHECK (not_before > 0),
    not_after INTEGER NOT NULL CHECK (not_after > not_before),
    created_at INTEGER NOT NULL CHECK (created_at > 0),
    revoked_at INTEGER CHECK (revoked_at IS NULL OR revoked_at >= created_at)
) WITHOUT ROWID;

CREATE INDEX idx_remote_proxy_peer_certificate_server_generation
    ON remote_proxy_peer_certificate(server_id, trust_generation);

CREATE TRIGGER remote_proxy_peer_certificate_identity_immutable
BEFORE UPDATE OF certificate_sha256, server_id, trust_generation, not_before, not_after, created_at
ON remote_proxy_peer_certificate
BEGIN
    SELECT RAISE(ABORT, 'remote proxy peer certificate identity is immutable');
END;

CREATE TRIGGER remote_proxy_peer_certificate_revoke_once
BEFORE UPDATE OF revoked_at ON remote_proxy_peer_certificate
WHEN OLD.revoked_at IS NOT NULL OR NEW.revoked_at IS NULL OR NEW.revoked_at < OLD.created_at
BEGIN
    SELECT RAISE(ABORT, 'remote proxy peer certificate revocation is one-way');
END;

CREATE TRIGGER remote_proxy_peer_certificate_no_delete
BEFORE DELETE ON remote_proxy_peer_certificate
BEGIN
    SELECT RAISE(ABORT, 'remote proxy peer certificate records are immutable');
END;

CREATE TRIGGER remote_proxy_peer_certificate_insert_unrevoked
BEFORE INSERT ON remote_proxy_peer_certificate
WHEN NEW.revoked_at IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'proxy peer certificate must be enrolled unrevoked');
END;
