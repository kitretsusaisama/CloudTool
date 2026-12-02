-- Migration 0037: app_runtime_config
-- Resource limits, network isolation, port policies, and volume mounts

CREATE TABLE IF NOT EXISTS app_runtime_config (
    app_id          BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    cpu_quota       REAL CHECK (cpu_quota IS NULL OR cpu_quota > 0),
    memory_max      INTEGER CHECK (memory_max IS NULL OR memory_max >= 1048576),
    pids_max        INTEGER CHECK (pids_max IS NULL OR pids_max >= 1),
    network_policy  TEXT NOT NULL DEFAULT 'isolated' CHECK (network_policy IN ('isolated','egress')),
    egress_allow    TEXT,        -- JSON array of {cidr, port?}; NULL under 'isolated'
    port_policy     TEXT NOT NULL DEFAULT 'none' CHECK (port_policy IN ('none','allowlist')),
    port_allowlist  TEXT,        -- JSON array of ports; NULL under 'none'
    userns_mode     TEXT NOT NULL DEFAULT 'host' CHECK (userns_mode IN ('host','remap')),
    read_only_root  INTEGER NOT NULL DEFAULT 0 CHECK (read_only_root IN (0,1)),
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS app_mount (
    id        BLOB PRIMARY KEY,
    app_id    BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    source    TEXT NOT NULL,      -- host path, validated to be under the app's data root
    target    TEXT NOT NULL,
    read_only INTEGER NOT NULL DEFAULT 0 CHECK (read_only IN (0,1)),
    UNIQUE(app_id, target)
);

