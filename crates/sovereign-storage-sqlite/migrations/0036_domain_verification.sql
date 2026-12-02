-- 0036_domain_verification.sql
-- F10: Domain verification gate and route policy (Phase 09.2 & 09.3)

ALTER TABLE domain ADD COLUMN verification_token TEXT;
ALTER TABLE domain ADD COLUMN verified_at INTEGER;
ALTER TABLE domain ADD COLUMN verification_method TEXT
    CHECK (verification_method IS NULL OR verification_method IN ('dns-txt','http-01','manual'));

ALTER TABLE domain ADD COLUMN route_timeout_secs INTEGER
    CHECK (route_timeout_secs IS NULL OR route_timeout_secs BETWEEN 1 AND 3600);
ALTER TABLE domain ADD COLUMN rate_limit_rps INTEGER
    CHECK (rate_limit_rps IS NULL OR rate_limit_rps BETWEEN 1 AND 100000);
ALTER TABLE domain ADD COLUMN rate_limit_burst INTEGER;

-- Bootstrap existing domains so upgrade keeps existing installs serving:
UPDATE domain
SET verified_at = created_at,
    verification_method = 'manual'
WHERE verified_at IS NULL;

