-- 0040_cloud_credential.sql
-- Encrypted cloud provider credentials (Phase 12.1)

CREATE TABLE IF NOT EXISTS cloud_credential (
    id            BLOB PRIMARY KEY,
    provider      TEXT NOT NULL,
    account       TEXT NOT NULL,
    ciphertext    BLOB NOT NULL,
    fingerprint   TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    rotated_at    INTEGER,
    created_by    TEXT NOT NULL,
    UNIQUE (provider, account)
);

CREATE INDEX IF NOT EXISTS idx_cloud_credential_lookup
    ON cloud_credential (provider, account);

