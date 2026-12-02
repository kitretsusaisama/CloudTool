-- 0019_join_token.sql
-- V1.0: one-time join tokens for agent enrollment. The control
-- plane issues a token at `sovereign server add` time; the
-- agent enters the token through a hidden prompt; secrets must not be argv.
-- and the row is marked consumed.
CREATE TABLE join_token (
    token       TEXT PRIMARY KEY,
    server_id   BLOB NOT NULL REFERENCES server(id),
    ssh_key_id  BLOB NOT NULL REFERENCES ssh_key(id),
    expires_at  INTEGER NOT NULL,
    consumed_at INTEGER
);

CREATE INDEX idx_join_token_server ON join_token(server_id);