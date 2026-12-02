-- 0033_update_policy.sql — the host remembers what it is allowed to
-- follow (doc 06, phase 06.2; operator decision D5).
--
-- Why this table exists
-- ---------------------
-- Before this migration the update channel was a per-invocation CLI
-- flag. Every run of `sovereign update apply --channel X` was its own
-- decision, so nothing stopped an operator — or a cron line, or a
-- half-remembered runbook snippet — from pointing a host at a channel
-- it was never meant to follow. The host had no opinion of its own;
-- it did whatever the last command said.
--
-- The policy is therefore host state, not a flag: it lives here, is
-- read by `sovereign update apply` (which refuses a channel outside
-- it), and is what the scheduled check in phase 06.4 schedules from.
--
-- One row, id = 1
-- ---------------
-- Same shape as `proxy_route_state` (0027): there is exactly one host
-- per database, so there is nothing to key by. CHECK(id = 1) turns
-- "two rows somehow" into a constraint violation instead of an
-- arbitrary `LIMIT 1` read that silently picks one.
--
-- `auto` is deliberately in the CHECK constraint
-- ----------------------------------------------
-- D5 says manual apply only: the daemon never swaps its own binary
-- unattended. `auto` is nonetheless accepted by the schema so that
-- enabling it later is a code change, not a migration. Encoding an
-- unimplemented policy as a *runtime refusal* rather than as an
-- absent field is what keeps the decision auditable: a host that says
-- `auto` gets a clear "not permitted in this release" instead of
-- silently doing nothing.
CREATE TABLE IF NOT EXISTS host_update_policy (
    id            INTEGER PRIMARY KEY CHECK (id = 1),   -- singleton, like proxy_route_state
    channel       TEXT NOT NULL DEFAULT 'stable' CHECK (channel IN ('stable','rc','nightly')),
    pinned_version TEXT,          -- NULL = follow the channel
    apply_policy  TEXT NOT NULL DEFAULT 'on_request'
                  CHECK (apply_policy IN ('never','on_request','auto')),
    check_interval_secs INTEGER NOT NULL DEFAULT 86400,
    updated_at    INTEGER NOT NULL,
    updated_by    TEXT NOT NULL
);

-- Evidence: a host that rolled back must not look like a host that
-- never updated (doc 06, phase 06.5).
--
-- `rolled_back_at` (0004) records *when*. These three record *what
-- was undone and on whose authority*, which is the part an operator
-- needs during an incident and the part the audit story was missing.
ALTER TABLE update_history ADD COLUMN rolled_back_from TEXT;
ALTER TABLE update_history ADD COLUMN rollback_reason TEXT;
ALTER TABLE update_history ADD COLUMN rolled_back_by TEXT;
