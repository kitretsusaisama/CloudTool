-- Migration 0032_notifier_secret.sql
-- V1 fix: the channel config no longer holds secret material in cleartext.
ALTER TABLE notifier_channel ADD COLUMN config_secret_ref TEXT;

-- One event, many channels. A subscription is (topic pattern -> channel).
CREATE TABLE IF NOT EXISTS outbox_subscription (
    id          BLOB PRIMARY KEY,
    topic       TEXT NOT NULL CHECK (length(topic) BETWEEN 1 AND 96),
    channel_id  BLOB NOT NULL REFERENCES notifier_channel(id) ON DELETE CASCADE,
    min_severity TEXT NOT NULL DEFAULT 'info' CHECK (min_severity IN ('info','warning','critical')),
    enabled     INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    created_at  INTEGER NOT NULL,
    UNIQUE(topic, channel_id)
);

-- Enqueue-side idempotency: the same fact twice is delivered once.
ALTER TABLE event_outbox ADD COLUMN dedupe_key TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS uq_outbox_dedupe
    ON event_outbox(dedupe_key)
    WHERE dedupe_key IS NOT NULL AND state IN ('pending','delivering');

