-- 0021_api_token_expiry_index.sql — V1.1 login-token retention.
--
-- Every successful `POST /api/v1/auth/login` mints a fresh API token row
-- (name `login-<unix>-<prefix>`) that expires 30 days out. The auth
-- middleware rejects expired rows, but nothing deleted them, so the
-- `api_token` table grew by one row per login, forever. This migration
-- adds the index that makes the new prune DELETE cheap; the actual
-- pruning lives in `user::prune_expired_api_tokens`.
--
-- Partial (WHERE expires_at IS NOT NULL): never-expiring operator tokens
-- (CI/CD deploy keys, `expires_at = NULL`) are excluded, so the index
-- stays proportional to the expiring-login-token population, not the
-- whole table.

CREATE INDEX IF NOT EXISTS idx_api_token_expires
    ON api_token(expires_at)
    WHERE expires_at IS NOT NULL;
