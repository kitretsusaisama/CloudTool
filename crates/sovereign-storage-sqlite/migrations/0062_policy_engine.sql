-- P23: installed Rego policy packs and tamper-evident decision history.
-- Built-in sources ship in the sovereign-policy-rego crate; this table stores
-- their operator-controlled enablement, while custom sources are stored here.
CREATE TABLE policy_pack (
    pack_id       TEXT PRIMARY KEY,
    package       TEXT NOT NULL,
    source        TEXT,
    sha256        TEXT,
    version       INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    builtin       INTEGER NOT NULL DEFAULT 0 CHECK (builtin IN (0,1)),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    updated_by    TEXT NOT NULL,
    CHECK (
        (builtin = 1 AND source IS NULL AND sha256 IS NULL)
        OR
        (builtin = 0 AND source IS NOT NULL AND length(sha256) = 64)
    )
);

CREATE TABLE policy_evaluation (
    id             TEXT PRIMARY KEY,
    app_id         BLOB,
    app_name       TEXT,
    environment    TEXT NOT NULL CHECK (environment IN ('dev','staging','prod')),
    action         TEXT NOT NULL,
    decision       TEXT NOT NULL CHECK (decision IN ('allow','deny','warn')),
    reasons_json   TEXT NOT NULL,
    input_sha256   TEXT NOT NULL CHECK (length(input_sha256) = 64),
    policy_sha256  TEXT NOT NULL CHECK (length(policy_sha256) = 64),
    evaluated_packs_json TEXT NOT NULL,
    actor          TEXT NOT NULL,
    evaluated_at   INTEGER NOT NULL,
    warn_override  INTEGER NOT NULL DEFAULT 0 CHECK (warn_override IN (0,1))
);

CREATE INDEX idx_policy_evaluation_app_time
    ON policy_evaluation(app_id, evaluated_at DESC);
CREATE INDEX idx_policy_evaluation_decision_time
    ON policy_evaluation(decision, evaluated_at DESC);

INSERT INTO policy_pack (pack_id, package, source, sha256, version, enabled, builtin, created_at, updated_at, updated_by)
VALUES
 ('baseline', 'data.sovereign.baseline', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('cost', 'data.sovereign.cost', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('compliance', 'data.sovereign.compliance', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('migrations.expand_contract_required', 'data.sovereign.migrations.expand_contract_required', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('migrations.lock_timeout_required', 'data.sovereign.migrations.lock_timeout_required', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('migrations.large_table_alter_warn', 'data.sovereign.migrations.large_table_alter_warn', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23'),
 ('migrations.concurrent_index_required', 'data.sovereign.migrations.concurrent_index_required', NULL, NULL, 1, 1, 1, unixepoch(), unixepoch(), 'system:p23');
