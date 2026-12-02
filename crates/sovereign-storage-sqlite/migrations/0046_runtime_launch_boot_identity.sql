-- Bind an in-flight launch to the exact host boot that received its permit.
-- This closes the crash window where the host rebooted after durable Creating
-- but before the process PID/start-time tuple was committed.
ALTER TABLE runtime_workload ADD COLUMN launch_attempt_boot_id TEXT
    CHECK (launch_attempt_boot_id IS NULL OR length(launch_attempt_boot_id) = 36);

DROP TRIGGER runtime_workload_launch_intent_insert_guard;
DROP TRIGGER runtime_workload_launch_intent_update_guard;

CREATE TRIGGER runtime_workload_launch_intent_insert_guard
BEFORE INSERT ON runtime_workload
WHEN NOT (
    (NEW.launch_attempt_id IS NULL AND NEW.launch_attempt_generation IS NULL AND NEW.launch_attempt_fence IS NULL AND NEW.launch_started_at IS NULL AND NEW.launch_attempt_boot_id IS NULL)
 OR (NEW.launch_attempt_id IS NOT NULL AND length(NEW.launch_attempt_id) = 36 AND NEW.launch_attempt_generation IS NOT NULL AND NEW.launch_attempt_generation > 0 AND NEW.launch_attempt_fence IS NOT NULL AND NEW.launch_attempt_fence > 0 AND NEW.launch_started_at IS NOT NULL AND NEW.launch_started_at >= 0 AND NEW.launch_attempt_boot_id IS NOT NULL AND length(NEW.launch_attempt_boot_id) = 36)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime launch intent must be complete or absent');
END;

CREATE TRIGGER runtime_workload_launch_intent_update_guard
BEFORE UPDATE OF launch_attempt_id, launch_attempt_generation, launch_attempt_fence, launch_started_at, launch_attempt_boot_id
ON runtime_workload
WHEN NOT (
    (NEW.launch_attempt_id IS NULL AND NEW.launch_attempt_generation IS NULL AND NEW.launch_attempt_fence IS NULL AND NEW.launch_started_at IS NULL AND NEW.launch_attempt_boot_id IS NULL)
 OR (NEW.launch_attempt_id IS NOT NULL AND length(NEW.launch_attempt_id) = 36 AND NEW.launch_attempt_generation IS NOT NULL AND NEW.launch_attempt_generation > 0 AND NEW.launch_attempt_fence IS NOT NULL AND NEW.launch_attempt_fence > 0 AND NEW.launch_started_at IS NOT NULL AND NEW.launch_started_at >= 0 AND NEW.launch_attempt_boot_id IS NOT NULL AND length(NEW.launch_attempt_boot_id) = 36)
)
BEGIN
    SELECT RAISE(ABORT, 'runtime launch intent must be complete or absent');
END;
