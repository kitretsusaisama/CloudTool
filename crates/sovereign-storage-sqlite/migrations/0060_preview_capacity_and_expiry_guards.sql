-- Every non-destroyed preview occupies a finite TTL, including failed rows
-- retained for inspection and rows waiting for teardown. A missing expiry
-- must never create an immortal shadow environment.
CREATE TRIGGER IF NOT EXISTS trg_preview_open_requires_expiry_insert
BEFORE INSERT ON preview_environment
WHEN NEW.status <> 'destroyed' AND NEW.expires_at IS NULL
BEGIN
    SELECT RAISE(ABORT, 'non-destroyed preview requires expires_at');
END;

CREATE TRIGGER IF NOT EXISTS trg_preview_open_requires_expiry_update
BEFORE UPDATE OF status, expires_at ON preview_environment
WHEN NEW.status <> 'destroyed' AND NEW.expires_at IS NULL
BEGIN
    SELECT RAISE(ABORT, 'non-destroyed preview requires expires_at');
END;
