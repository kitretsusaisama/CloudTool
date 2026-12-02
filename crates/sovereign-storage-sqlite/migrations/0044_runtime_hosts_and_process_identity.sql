-- P10.02-P10.06: trusted host inventory, atomic resource reservations, and
-- reboot/PID-reuse-safe process identity. Host registration is restricted to
-- the authenticated host-agent enrollment boundary; this table is not public API.
CREATE TABLE runtime_host (
    host_id                    BLOB PRIMARY KEY CHECK (length(host_id) = 16),
    node_identity              TEXT NOT NULL UNIQUE CHECK (length(node_identity) = 64),
    boot_id                    TEXT NOT NULL CHECK (length(boot_id) = 36),
    status                     TEXT NOT NULL CHECK (status IN ('active','draining','offline','quarantined')),
    architecture               TEXT NOT NULL CHECK (length(architecture) BETWEEN 1 AND 32),
    agent_version              TEXT NOT NULL CHECK (length(agent_version) BETWEEN 1 AND 64),
    cpu_capacity_millis        INTEGER NOT NULL CHECK (cpu_capacity_millis > 0),
    memory_capacity_bytes      INTEGER NOT NULL CHECK (memory_capacity_bytes > 0),
    pids_capacity              INTEGER NOT NULL CHECK (pids_capacity > 0),
    controllers_json           TEXT NOT NULL CHECK (json_valid(controllers_json)),
    capabilities_json          TEXT NOT NULL CHECK (json_valid(capabilities_json)),
    isolation_classes_json     TEXT NOT NULL CHECK (json_valid(isolation_classes_json)),
    labels_json                TEXT NOT NULL CHECK (json_valid(labels_json)),
    host_generation            INTEGER NOT NULL DEFAULT 1 CHECK (host_generation > 0),
    heartbeat_at               INTEGER NOT NULL CHECK (heartbeat_at >= 0),
    created_at                 INTEGER NOT NULL,
    updated_at                 INTEGER NOT NULL
);
CREATE INDEX idx_runtime_host_admission
    ON runtime_host (status, heartbeat_at, architecture);

CREATE TABLE runtime_workload_assignment (
    workload_id                BLOB PRIMARY KEY REFERENCES runtime_workload(workload_id) ON DELETE CASCADE,
    host_id                    BLOB NOT NULL REFERENCES runtime_host(host_id),
    workload_generation        INTEGER NOT NULL CHECK (workload_generation > 0),
    host_generation             INTEGER NOT NULL CHECK (host_generation > 0),
    cpu_millis                 INTEGER NOT NULL CHECK (cpu_millis > 0),
    memory_bytes               INTEGER NOT NULL CHECK (memory_bytes > 0),
    pids_count                 INTEGER NOT NULL CHECK (pids_count > 0),
    assigned_at                INTEGER NOT NULL CHECK (assigned_at >= 0)
);
CREATE INDEX idx_runtime_assignment_host ON runtime_workload_assignment (host_id, assigned_at);

ALTER TABLE runtime_workload ADD COLUMN runtime_start_time INTEGER CHECK (runtime_start_time IS NULL OR runtime_start_time > 0);
ALTER TABLE runtime_workload ADD COLUMN runtime_boot_id TEXT;
ALTER TABLE runtime_workload ADD COLUMN runtime_pid_namespace_inode INTEGER CHECK (runtime_pid_namespace_inode IS NULL OR runtime_pid_namespace_inode > 0);
ALTER TABLE runtime_workload ADD COLUMN restart_count INTEGER NOT NULL DEFAULT 0 CHECK (restart_count >= 0);
ALTER TABLE runtime_workload ADD COLUMN next_restart_at INTEGER CHECK (next_restart_at IS NULL OR next_restart_at >= 0);
ALTER TABLE runtime_workload ADD COLUMN last_exit_at INTEGER CHECK (last_exit_at IS NULL OR last_exit_at >= 0);
