-- S3.7 / V0.6: OIDC identity links.
--
-- Migration 0009 already added `user.oidc_subject`; this migration
-- adds the enforcing index. Every non-NULL subject must be unique so:
--   * looking up a user by subject is index-backed, and
--   * a login that would bind an already-bound subject (account
--     takeover via e-mail collision) fails loudly instead of silently
--     re-pointing the subject at another user.
CREATE UNIQUE INDEX idx_user_oidc_subject
    ON user(oidc_subject)
    WHERE oidc_subject IS NOT NULL;
