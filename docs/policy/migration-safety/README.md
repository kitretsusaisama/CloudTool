# Database migration safety policies

The P23 evaluator ships four migration-safety packs, enabled by default. They are separate rule packs so operators can disable an individual template with an audited `sovereign policy disable` action. The mandatory `baseline` pack cannot be disabled.

| Pack ID | Rule | Outcome |
|---|---|---|
| `migrations.expand_contract_required` | Destructive DDL must be supported by expand and backfill artifacts and checked against the next two release branches | DENY |
| `migrations.lock_timeout_required` | PostgreSQL deployments must declare `database.pool.lock_timeout` in `app.yaml` | DENY |
| `migrations.large_table_alter_warn` | `ALTER TABLE` on a table with at least 1,000,000 rows should use an online schema rewrite such as `pg_repack` | WARN |
| `migrations.concurrent_index_required` | Indexes on tables with at least 100,000 rows must use PostgreSQL `CONCURRENTLY` or MySQL `ALGORITHM=INPLACE, LOCK=NONE` | DENY |

## Input contract

The rules consume trusted facts under `input.app.db`, `input.app.migrations`, and `input.release`. The migration inspector is expected to provide each migration's name, table, DDL classification, row estimate, concurrency/algorithm/lock properties and expand/backfill evidence. `input.release.inventory_complete` must be true only after the source inspector has verified the next two release branches. A caller must never set these fields from an untrusted `app.yaml` declaration.

For PostgreSQL, the app manifest provides `database.pool.lock_timeout`, for example `5s`; the policy input normalizes this to `input.app.db.pool.lock_timeout`. For a large-table Postgres index, the inspector provides `creates_index=true`, `table_rows`, and `concurrent=true` only after parsing `CREATE INDEX CONCURRENTLY`. For MySQL it supplies `algorithm=INPLACE` and `lock=NONE` only when both clauses are actually present. Missing properties are treated as unsafe.

## WARN override

`migrations.large_table_alter_warn` produces WARN, not DENY. An operator may explicitly use `sovereign deploy --policy-warn-allow`. The flag is persisted in the job parameters and the evaluation row/audit event records `warn_override=true`. DENY is never overridden by this flag.

## Integration status

The rule modules and evaluator entrypoints exist. The current deploy-input adapter can read a PostgreSQL `lock_timeout` from the allowlisted app configuration. It does not yet scan the source repository, parse migration SQL, enumerate the next two branches, or query live table row counts. Until that trusted adapter exists, database-backed deployments fail closed because migration inventory is not attested. Treat that as an explicit integration blocker rather than assuming the migration templates are fully connected.

## Current runtime evidence adapter

The implementation now performs the bounded Git release/migration scan described above and queries fresh PostgreSQL catalog row estimates for tables touched by `ALTER TABLE` or index DDL. If an SQL file contains more than one affected table, if a configured Git deploy key is unavailable, or if statistics are older than 24 hours, the row-count evidence remains unknown and the Rego rule fails closed. A remote repository must expose the current branch and two following release branches using the documented SemVer branch convention.

The scanner intentionally refuses SQL procedural blocks/dollar-quoted functions and symlinked migration trees because those inputs cannot be safely classified by the bounded DDL tokenizer. It does not claim to be a complete SQL parser or to model every vendor-specific DDL statement. Teams using unsupported DDL must add explicit tested classifier support before allowing it through the policy engine.
