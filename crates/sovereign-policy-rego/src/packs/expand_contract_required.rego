package sovereign.migrations.expand_contract_required

import rego.v1

# `next_branches` must be supplied by a trusted source-control inspector.
# A migration that has no complete two-branch inventory is not considered safe.
deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  db := object.get(app, "db", {})
  db_engine := object.get(db, "engine", "")
  db_engine != ""
  release := object.get(input, "release", {})
  object.get(release, "inventory_complete", false) != true
  msg := "migration inventory for the next two release branches is not attested; refusing to infer expand/contract safety"
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "destructive", false) == true
  branches := object.get(object.get(input, "release", {}), "next_branches", [])
  count(branches) < 2
  msg := sprintf("migration %v is destructive; the next two release branches were not supplied", [migration.name])
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "destructive", false) == true
  object.get(migration, "expand_file_present", false) != true
  msg := sprintf("migration %v is destructive; add the matching migrations/expand file in the next two release branches", [migration.name])
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "destructive", false) == true
  object.get(migration, "backfill_file_present", false) != true
  msg := sprintf("migration %v is destructive; add the matching migrations/backfill file in the next two release branches", [migration.name])
}

warn contains msg if { false; msg := "" }
