-- P10: durable workload intent, observed state, and fenced reconciliation ownership.
-- Kernel cgroups are recoverable resources; this row is the authority for whether
-- a workload should exist. Never infer desired state from a cgroup directory.
CREATE TABLE runtime_workload (
    workload_id       BLOB PRIMARY KEY CHECK (length(workload_id) = 16),
    tenant_id         BLOB NOT NULL CHECK (length(tenant_id) = 16),
    app_id            BLOB NOT NULL CHECK (length(app_id) = 16),
    deployment_id     BLOB NOT NULL CHECK (length(deployment_id) = 16),
    host_id           BLOB CHECK (host_id IS NULL OR length(host_id) = 16),
    desired_state     TEXT NOT NULL CHECK (desired_state IN ('running','stopped')),
    observed_state    TEXT NOT NULL CHECK (observed_state IN ('unknown','creating','running','stopping','stopped','failed','orphaned')),
    generation        INTEGER NOT NULL CHECK (generation >= 1),
    fencing_token     INTEGER NOT NULL DEFAULT 0 CHECK (fencing_token >= 0),
    spec_json         TEXT NOT NULL CHECK (json_valid(spec_json)),
    spec_sha256       TEXT NOT NULL CHECK (length(spec_sha256) = 64),
    cgroup_name       TEXT NOT NULL UNIQUE,
    runtime_pid       INTEGER CHECK (runtime_pid IS NULL OR runtime_pid > 0),
    exit_code         INTEGER,
    failure_code      TEXT,
    lease_owner       TEXT,
    lease_expires_at  INTEGER,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    CHECK ((lease_owner IS NULL) = (lease_expires_at IS NULL))
);
CREATE INDEX idx_runtime_workload_reconcile
    ON runtime_workload (desired_state, observed_state, lease_expires_at, updated_at);
CREATE INDEX idx_runtime_workload_tenant_app
    ON runtime_workload (tenant_id, app_id, updated_at);
