-- 0015_servers_cloud.sql
-- V1.0: extend the server table for multi-cloud / multi-server
-- orchestration. Adds:
--   * Provisioning and Draining to the status CHECK constraint
--   * Canary to the role CHECK constraint
--   * cloud_provider, cloud_region, cloud_instance_id (for VMs
--     provisioned by sovereign)
--   * ssh_key_id (always set: even bare-metal boxes use a
--     sovereign-managed keypair)
--   * last_heartbeat_at (separate from last_seen; last_seen is
--     the last "anything happened" timestamp, last_heartbeat_at
--     is the last agent heartbeat)
--   * agent_version (the binary version the agent last reported)
--
-- SQLite CHECK constraints cannot be ALTER'd in place. We
-- recreate the table, copy the data, and swap the table names.
-- The old table is dropped at the end.
-- sqlx::migrate! wraps every migration file in a single
-- transaction automatically, so we do NOT use BEGIN/COMMIT here.

CREATE TABLE server_new (
    id            BLOB PRIMARY KEY,
    hostname      TEXT NOT NULL UNIQUE,
    role          TEXT NOT NULL CHECK (role IN ('control_plane','agent','canary')),
    api_url       TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('provisioning','healthy','unreachable','draining','drained','removed')),
    last_seen     INTEGER NOT NULL,
    cpu_cores     INTEGER,
    mem_mb        INTEGER,
    disk_gb       INTEGER,
    joined_at     INTEGER NOT NULL,
    cloud_provider     TEXT,
    cloud_region       TEXT,
    cloud_instance_id  TEXT,
    ssh_key_id         TEXT,
    last_heartbeat_at  INTEGER,
    agent_version      TEXT
);

INSERT INTO server_new (id, hostname, role, api_url, status,
                        last_seen, cpu_cores, mem_mb, disk_gb,
                        joined_at)
SELECT id, hostname, role, api_url, status, last_seen,
       cpu_cores, mem_mb, disk_gb, joined_at
FROM server;

DROP TABLE server;

ALTER TABLE server_new RENAME TO server;

CREATE INDEX idx_server_status            ON server(status);
CREATE INDEX idx_server_role              ON server(role);
CREATE INDEX idx_server_cloud_provider    ON server(cloud_provider);
CREATE INDEX idx_server_last_heartbeat_at ON server(last_heartbeat_at);