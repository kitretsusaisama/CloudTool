-- 0022_app_port.sql — the app's container port, and the host port
-- each deployment was actually bound to.
--
-- Why this migration exists
-- -----------------------
-- V0 hardcoded port 8080 in three places (the container spec, the
-- health probe, and the Caddy route) and the `app` table had no
-- `port` column at all. Two consequences, both shipping bugs:
--
--   1. `sovereign deploy --image=nginx:alpine` probed 127.0.0.1:8080
--      while nginx listens on 80, so every canonical smoke-test deploy
--      ended in `Failed`.
--   2. Every container bound the *same* fixed host port, so only one
--      app could exist per host and the blue-green strategy (old
--      version stays up until the new one is healthy) was
--      impossible.
--
-- The fix splits the two ports that were previously conflated:
--
--   - `app.port`           the port the app listens on INSIDE the
--                          container. Comes from `app.yaml`.
--   - `deployment.host_port` the loopback port the container was
--                          actually published on. Chosen by the
--                          container runtime (ephemeral) so two
--                          versions of the same app can be up at
--                          once. Recorded so the proxy, `sovereign
--                          logs`, and `sovereign domain add` all
--                          agree on where traffic is going.
--
-- `app.port` is NOT NULL with a default of 8080 so pre-existing rows
-- keep working and the Rust type can be a plain `u16` (no Option).
-- Rows created before this migration get 8080, which is what the
-- hardcoded value used to be.

ALTER TABLE app ADD COLUMN port INTEGER NOT NULL DEFAULT 8080;

ALTER TABLE deployment ADD COLUMN host_port INTEGER;

-- The proxy route for a hostname points at the host port of the
-- deployment that is currently serving. Index it so the lookup stays
-- a point query as the deployment history grows.
CREATE INDEX idx_deployment_host_port ON deployment(app_id, host_port);
