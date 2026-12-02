-- A server credential may be copied or restored onto a second process. Bearer
-- authentication alone therefore does not prove there is only one active
-- command executor. Fence every agent process with a server-owned lease.
ALTER TABLE server ADD COLUMN agent_instance_id TEXT;
ALTER TABLE server ADD COLUMN agent_instance_epoch INTEGER NOT NULL DEFAULT 0
    CHECK (agent_instance_epoch >= 0);
ALTER TABLE server ADD COLUMN agent_instance_lease_until INTEGER NOT NULL DEFAULT 0
    CHECK (agent_instance_lease_until >= 0);

CREATE INDEX IF NOT EXISTS idx_server_agent_instance_lease
    ON server (agent_instance_lease_until)
    WHERE agent_instance_id IS NOT NULL;
