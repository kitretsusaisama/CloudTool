-- P10.04: write-ahead launch intent. A process start is never authorized by a
-- cgroup directory alone; the agent must receive this fenced attempt identity.
ALTER TABLE runtime_workload ADD COLUMN launch_attempt_id TEXT;
ALTER TABLE runtime_workload ADD COLUMN launch_attempt_generation INTEGER;
ALTER TABLE runtime_workload ADD COLUMN launch_attempt_fence INTEGER;
ALTER TABLE runtime_workload ADD COLUMN launch_started_at INTEGER;

CREATE UNIQUE INDEX idx_runtime_workload_launch_attempt
    ON runtime_workload (launch_attempt_id)
    WHERE launch_attempt_id IS NOT NULL;
CREATE INDEX idx_runtime_workload_restart_due
    ON runtime_workload (desired_state, next_restart_at, restart_count);

-- Process identity is an all-or-nothing tuple. A partial PID record can never
-- be adopted or signalled after restart.
CREATE TRIGGER runtime_workload_process_identity_insert_guard
BEFORE INSERT ON runtime_workload
WHEN NOT (
    (NEW.runtime_pid IS NULL AND NEW.runtime_start_time IS NULL AND NEW.runtime_boot_id IS NULL AND NEW.runtime_pid_namespace_inode IS NULL)
 OR (NEW.runtime_pid IS NOT NULL AND NEW.runtime_start_time IS NOT NULL AND NEW.runtime_boot_id IS NOT NULL AND NEW.runtime_pid_namespace_inode IS NOT NULL)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime process identity must be complete or absent');
END;

CREATE TRIGGER runtime_workload_process_identity_update_guard
BEFORE UPDATE OF runtime_pid, runtime_start_time, runtime_boot_id, runtime_pid_namespace_inode
ON runtime_workload
WHEN NOT (
    (NEW.runtime_pid IS NULL AND NEW.runtime_start_time IS NULL AND NEW.runtime_boot_id IS NULL AND NEW.runtime_pid_namespace_inode IS NULL)
 OR (NEW.runtime_pid IS NOT NULL AND NEW.runtime_start_time IS NOT NULL AND NEW.runtime_boot_id IS NOT NULL AND NEW.runtime_pid_namespace_inode IS NOT NULL)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime process identity must be complete or absent');
END;

CREATE TRIGGER runtime_workload_launch_intent_insert_guard
BEFORE INSERT ON runtime_workload
WHEN NOT (
    (NEW.launch_attempt_id IS NULL AND NEW.launch_attempt_generation IS NULL AND NEW.launch_attempt_fence IS NULL AND NEW.launch_started_at IS NULL)
 OR (NEW.launch_attempt_id IS NOT NULL AND length(NEW.launch_attempt_id) = 36 AND NEW.launch_attempt_generation IS NOT NULL AND NEW.launch_attempt_generation > 0 AND NEW.launch_attempt_fence IS NOT NULL AND NEW.launch_attempt_fence > 0 AND NEW.launch_started_at IS NOT NULL AND NEW.launch_started_at >= 0)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime launch intent must be complete or absent');
END;

CREATE TRIGGER runtime_workload_launch_intent_update_guard
BEFORE UPDATE OF launch_attempt_id, launch_attempt_generation, launch_attempt_fence, launch_started_at
ON runtime_workload
WHEN NOT (
    (NEW.launch_attempt_id IS NULL AND NEW.launch_attempt_generation IS NULL AND NEW.launch_attempt_fence IS NULL AND NEW.launch_started_at IS NULL)
 OR (NEW.launch_attempt_id IS NOT NULL AND length(NEW.launch_attempt_id) = 36 AND NEW.launch_attempt_generation IS NOT NULL AND NEW.launch_attempt_generation > 0 AND NEW.launch_attempt_fence IS NOT NULL AND NEW.launch_attempt_fence > 0 AND NEW.launch_started_at IS NOT NULL AND NEW.launch_started_at >= 0)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime launch intent must be complete or absent');
END;
