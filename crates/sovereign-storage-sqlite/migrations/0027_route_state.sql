-- 0027_route_state.sql — durable desired-route generation for the
-- reconciler loop (V0.6 hosting blueprint §5.3, invariant 1).
--
-- Why this table exists
-- ---------------------
-- The reconciler converges the ingress engine on the route set the
-- inventory *implies* (apps x hostnames x the current healthy
-- deployment's host port). Before this migration that intent lived
-- only in the engine's own config file: a crash between "the engine
-- has the new config" and "someone knows about it" left the control
-- plane unable to tell a completed rollout from an interrupted one.
--
-- So every attempt is checkpointed here FIRST: `generation` is the
-- intent, `applied_generation` is the highest generation an engine
-- was *verified* serving (via inspect, not "the call returned Ok").
-- `applied_generation < generation` after a restart means "resume
-- the attempt" — delivering `desired_json`, not a re-derived guess.
--
-- One row, id = 1: the daemon runs one reconciler against one
-- ingress engine (one engine per public listener), so there is
-- nothing to key by. CHECK(id = 1) makes "two rows somehow" a
-- constraint violation instead of an arbitrary `LIMIT 1` read.

CREATE TABLE proxy_route_state (
    id                 INTEGER PRIMARY KEY CHECK (id = 1),
    generation         INTEGER NOT NULL,
    desired_json       TEXT NOT NULL,                   -- JSON array of DesiredRoute, sorted
    applied_generation INTEGER NOT NULL DEFAULT 0,
    updated_at         INTEGER NOT NULL                 -- unix seconds
);
