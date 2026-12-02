-- 0026_certificates.sql — certificate inventory and operation
-- checkpoints (V0.6 hosting blueprint §4.3 / §8, Phase 2 "certificate
-- lifecycle").
--
-- Why these tables exist
-- ---------------------
-- Before this migration the only TLS state in the control plane was
-- two columns on `domain` (`tls_status`, `tls_expires`) — enough for
-- "Caddy manages it, we watch it", not enough for Sovereign-owned
-- issuance. The blueprint's #1 risk is dual ownership of TLS and a
-- control plane that "records success while the real server is in a
-- different state"; both live here as durable rows:
--
--   * `certificate_assignments` is the inventory: one row per
--     managed certificate, its hostname set, its lifecycle status
--     (the `CertificateStatus` FSM, enforced in the storage layer —
--     the same chokepoint pattern as `deployment.status`), and the
--     material *metadata* only.
--   * `certificate_operations` is the crash window: every external
--     mutation (ACME order, DNS change, proxy delivery) opens a row
--     before the attempt and closes it after, so a process that died
--     mid-order is visible to the reconciler instead of lost
--     (required invariant 1).
--
-- What is deliberately NOT here
-- -----------------------------
-- Private keys. Keys live in the protected certificate directory on
-- the target server with strict filesystem permissions (§4.3); this
-- schema stores fingerprints and validity windows only (invariant 8:
-- audit and inventory without secret material).
--
-- Ambiguity guard (invariant 4)
-- -----------------------------
-- `hostnames_key` is the canonical sorted-comma form of the covered
-- hostname set, written by the storage layer alongside the JSON
-- column. The partial unique index makes "one *serving* certificate
-- per hostname set per server" a schema fact, not a convention;
-- historical rows (`revoked`, `expired`) are exempt so recovery and
-- audit keep working after rotation.

CREATE TABLE certificate_assignments (
    id                     BLOB PRIMARY KEY,                  -- CertificateId(Uuid), 16 bytes
    server_id              BLOB NOT NULL REFERENCES server(id),
    hostnames              TEXT NOT NULL,                     -- JSON array, sorted + normalized
    hostnames_key          TEXT NOT NULL,                     -- canonical set key for the unique index
    issuer                 TEXT NOT NULL,                     -- 'letsencrypt' | 'letsencrypt-staging' | ...
    challenge              TEXT NOT NULL CHECK (challenge IN ('dns-01','http-01')),
    acme_account_ref       TEXT,                              -- account URL, never credentials
    dns_provider_ref       TEXT,                              -- dns_provider_configs row id, never credentials
    fingerprint_sha256     TEXT,                              -- DER leaf fingerprint once issued
    not_before             INTEGER,
    not_after              INTEGER,
    status                 TEXT NOT NULL CHECK (status IN
        ('pending','issuing','issued','deploying','active','renewal_due',
         'renewal_failed','degraded','expired','revoked')) DEFAULT 'pending',
    deployment_target      TEXT,                              -- e.g. 'proxy:server-01'
    generation             INTEGER NOT NULL DEFAULT 0,        -- delivered-material generation
    last_successful_reload INTEGER,
    failure_reason         TEXT,
    retry_after            INTEGER,                           -- durable retry schedule
    alert_dispatched       INTEGER NOT NULL DEFAULT 0,        -- 0/1: stop re-alerting every sweep
    actor                  TEXT NOT NULL DEFAULT 'system',    -- 'user:<id>' | 'system' — last lifecycle actor
    created_at             INTEGER NOT NULL,
    updated_at             INTEGER NOT NULL,
    version                INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX idx_certificate_server     ON certificate_assignments(server_id);
CREATE INDEX idx_certificate_status     ON certificate_assignments(status);
CREATE INDEX idx_certificate_renewal    ON certificate_assignments(status, not_after);
CREATE INDEX idx_certificate_retry      ON certificate_assignments(status, retry_after);

CREATE UNIQUE INDEX uq_certificate_hostnames_active
    ON certificate_assignments(server_id, hostnames_key)
    WHERE status NOT IN ('revoked','expired');

CREATE TABLE certificate_operations (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    certificate_id BLOB NOT NULL REFERENCES certificate_assignments(id),
    kind           TEXT NOT NULL CHECK (kind IN ('issue','renew','deploy','revoke')),
    status         TEXT NOT NULL CHECK (status IN ('pending','running','succeeded','failed')) DEFAULT 'running',
    error          TEXT,
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER
);

CREATE INDEX idx_certificate_operation_cert ON certificate_operations(certificate_id);
CREATE INDEX idx_certificate_operation_open ON certificate_operations(status)
    WHERE status IN ('pending','running');
