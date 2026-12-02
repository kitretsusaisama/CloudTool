-- P11 command delivery is at-least-once. A poll response can be lost after
-- the dispatch transaction commits; a time-bounded delivery lease allows
-- the same durable command ID to be redelivered without minting a new effect.
ALTER TABLE agent_command ADD COLUMN delivery_lease_until INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agent_command ADD COLUMN delivery_count INTEGER NOT NULL DEFAULT 0 CHECK (delivery_count >= 0);

-- Existing dispatched commands had no delivery lease. Make them immediately
-- recoverable rather than leaving them stranded forever after upgrade.
UPDATE agent_command
   SET delivery_lease_until = 0
 WHERE state = 'dispatched';

CREATE INDEX IF NOT EXISTS idx_agent_command_delivery_due
    ON agent_command (server_id, state, delivery_lease_until, created_at)
    WHERE state IN ('pending','dispatched');
