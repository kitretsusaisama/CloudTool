-- P11.28i: per-server durable CA/CRL trust-generation high-water marks.
-- Each activation host rotates its trust independently. Rows are immutable
-- by server identity, monotonic by generation, and cannot be deleted.

CREATE TABLE remote_proxy_trust_generation (
    server_id BLOB PRIMARY KEY NOT NULL CHECK (length(server_id) = 16)
        REFERENCES server(id) ON DELETE RESTRICT,
    trust_generation INTEGER NOT NULL CHECK (trust_generation > 0),
    bundle_sha256 TEXT NOT NULL CHECK (
        length(bundle_sha256) = 64
        AND bundle_sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    activated_at_unix INTEGER NOT NULL CHECK (activated_at_unix > 0)
) STRICT;

CREATE TRIGGER remote_proxy_trust_generation_monotonic
BEFORE UPDATE ON remote_proxy_trust_generation
WHEN NEW.server_id != OLD.server_id
  OR NEW.trust_generation <= OLD.trust_generation
  OR NEW.activated_at_unix < OLD.activated_at_unix
BEGIN
    SELECT RAISE(ABORT, 'remote proxy trust generation must advance monotonically per server');
END;

CREATE TRIGGER remote_proxy_trust_generation_no_delete
BEFORE DELETE ON remote_proxy_trust_generation
BEGIN
    SELECT RAISE(ABORT, 'remote proxy trust generation cannot be deleted');
END;
