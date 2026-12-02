-- Enforce P10 assignment invariants at the storage boundary as well as in the
-- admission transaction. This protects against future writers that omit the
-- Rust-side capacity calculation or host/workload generation checks.

CREATE TRIGGER runtime_assignment_insert_guard
BEFORE INSERT ON runtime_workload_assignment
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM runtime_host h
        WHERE h.host_id=NEW.host_id
          AND h.host_generation=NEW.host_generation
          AND h.status='active'
    ) THEN RAISE(ABORT, 'assignment host generation is stale or host is not active') END;

    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM runtime_workload w
        WHERE w.workload_id=NEW.workload_id
          AND w.generation=NEW.workload_generation
          AND w.desired_state='running'
          AND w.runtime_pid IS NULL
    ) THEN RAISE(ABORT, 'assignment workload generation is stale or workload is not admissible') END;

    SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM runtime_workload_assignment WHERE workload_id=NEW.workload_id)
        AND COALESCE((SELECT SUM(cpu_millis) FROM runtime_workload_assignment WHERE host_id=NEW.host_id),0) + NEW.cpu_millis
        > (SELECT cpu_capacity_millis FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host CPU reservation capacity exceeded') END;

    SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM runtime_workload_assignment WHERE workload_id=NEW.workload_id)
        AND COALESCE((SELECT SUM(memory_bytes) FROM runtime_workload_assignment WHERE host_id=NEW.host_id),0) + NEW.memory_bytes
        > (SELECT memory_capacity_bytes FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host memory reservation capacity exceeded') END;

    SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM runtime_workload_assignment WHERE workload_id=NEW.workload_id)
        AND COALESCE((SELECT SUM(pids_count) FROM runtime_workload_assignment WHERE host_id=NEW.host_id),0) + NEW.pids_count
        > (SELECT pids_capacity FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host PID reservation capacity exceeded') END;
END;

CREATE TRIGGER runtime_assignment_update_guard
BEFORE UPDATE ON runtime_workload_assignment
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM runtime_host h
        WHERE h.host_id=NEW.host_id
          AND h.host_generation=NEW.host_generation
          AND h.status='active'
    ) THEN RAISE(ABORT, 'assignment host generation is stale or host is not active') END;

    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM runtime_workload w
        WHERE w.workload_id=NEW.workload_id
          AND w.generation=NEW.workload_generation
          AND w.desired_state='running'
          AND w.runtime_pid IS NULL
    ) THEN RAISE(ABORT, 'assignment workload generation is stale or workload is not admissible') END;

    SELECT CASE WHEN
        COALESCE((SELECT SUM(cpu_millis) FROM runtime_workload_assignment WHERE host_id=NEW.host_id AND workload_id<>OLD.workload_id),0) + NEW.cpu_millis
        > (SELECT cpu_capacity_millis FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host CPU reservation capacity exceeded') END;

    SELECT CASE WHEN
        COALESCE((SELECT SUM(memory_bytes) FROM runtime_workload_assignment WHERE host_id=NEW.host_id AND workload_id<>OLD.workload_id),0) + NEW.memory_bytes
        > (SELECT memory_capacity_bytes FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host memory reservation capacity exceeded') END;

    SELECT CASE WHEN
        COALESCE((SELECT SUM(pids_count) FROM runtime_workload_assignment WHERE host_id=NEW.host_id AND workload_id<>OLD.workload_id),0) + NEW.pids_count
        > (SELECT pids_capacity FROM runtime_host WHERE host_id=NEW.host_id)
    THEN RAISE(ABORT, 'host PID reservation capacity exceeded') END;
END;

CREATE TRIGGER runtime_assignment_delete_guard
BEFORE DELETE ON runtime_workload_assignment
WHEN NOT EXISTS (
    SELECT 1 FROM runtime_workload w
    WHERE w.workload_id=OLD.workload_id
      AND w.runtime_pid IS NULL
      AND w.observed_state IN ('stopped','failed')
)
BEGIN
    SELECT RAISE(ABORT, 'assignment cannot be released before terminal empty observation');
END;
