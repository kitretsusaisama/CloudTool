-- S4: Notification channels + delivery log.
-- Stream B of the MNC plan: the sovereign-notify crate.

CREATE TABLE IF NOT EXISTS notifier_channel (
    id          BLOB PRIMARY KEY,                       -- UUID v4
    label       TEXT NOT NULL,
    kind        TEXT NOT NULL,                          -- "log" | "webhook" | "slack" | ...
    config_json TEXT NOT NULL,                          -- channel-specific config
    enabled     INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL,
    UNIQUE(label)
);

CREATE INDEX idx_notifier_channel_kind ON notifier_channel(kind);

-- Append-only delivery log. We use a plain table (no triggers yet
-- because the audit table is the source of truth for "what
-- happened" and notifier_event is just a per-channel dedupe +
-- latency record). The V1.5 hardening is to add the same
-- audit_no_update / audit_no_delete triggers here.
CREATE TABLE IF NOT EXISTS notifier_event (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id    BLOB NOT NULL REFERENCES notifier_channel(id) ON DELETE CASCADE,
    severity      TEXT NOT NULL,
    title         TEXT NOT NULL,
    body          TEXT NOT NULL,
    target        TEXT,
    dedupe_key    TEXT,                                 -- channel-provided; idempotency
    status        TEXT NOT NULL,                        -- "ok" | "error"
    error_message TEXT,
    latency_ms    INTEGER NOT NULL,
    ts            INTEGER NOT NULL                      -- when the delivery finished
);

CREATE INDEX idx_notifier_event_channel_ts ON notifier_event(channel_id, ts);
CREATE INDEX idx_notifier_event_target ON notifier_event(target);
