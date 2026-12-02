-- 0028_authz.sql — durable login throttle and account lockout (B8).
--
-- The per-IP limiter in `daemon.rs` lives in process memory, so a
-- restart (a deploy, a crash, a container bounce) hands an attacker a
-- fresh budget. This table is the durable ledger the login path counts
-- from: one row per failed password attempt, keyed by the submitted
-- email and the client IP.
--
-- Lockout is *derived*, not stored: an account is locked while its
-- failures inside the window meet the threshold. That keeps the
-- ledger the single source of truth — there is no lock row that can
-- disagree with the failures, and a successful login (or an
-- administrator's `user unlock`) simply deletes the rows.
--
-- No audit evidence lives here; the daily retention sweep prunes old
-- rows by `ts`. `audit_event` remains the append-only record of
-- logins and unlocks.

CREATE TABLE IF NOT EXISTS login_failure (
    id    INTEGER PRIMARY KEY AUTOINCREMENT,
    email TEXT    NOT NULL,
    ip    TEXT    NOT NULL,
    ts    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_login_failure_ip_ts
    ON login_failure (ip, ts);

CREATE INDEX IF NOT EXISTS idx_login_failure_email_ts
    ON login_failure (email, ts);
