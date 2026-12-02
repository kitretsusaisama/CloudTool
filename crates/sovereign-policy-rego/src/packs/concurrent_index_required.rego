package sovereign.migrations.concurrent_index_required

import rego.v1

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  migration.creates_index == true
  object.get(migration, "table_rows", 0) >= 100000
  db := object.get(app, "db", {})
  object.get(db, "engine", "") == "postgres"
  object.get(migration, "concurrent", false) != true
  msg := sprintf("migration %v would lock '%v' (%v rows); use CREATE INDEX CONCURRENTLY", [migration.name, migration.table, migration.table_rows])
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  migration.creates_index == true
  object.get(migration, "table_rows", 0) >= 100000
  db := object.get(app, "db", {})
  object.get(db, "engine", "") == "mysql"
  object.get(migration, "algorithm", "") != "INPLACE"
  msg := sprintf("migration %v creates an index on '%v' (%v rows); use ALGORITHM=INPLACE", [migration.name, migration.table, migration.table_rows])
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  migration.creates_index == true
  object.get(migration, "table_rows", 0) >= 100000
  db := object.get(app, "db", {})
  object.get(db, "engine", "") == "mysql"
  object.get(migration, "lock", "") != "NONE"
  msg := sprintf("migration %v creates an index on '%v' (%v rows); use LOCK=NONE", [migration.name, migration.table, migration.table_rows])
}

warn contains msg if { false; msg := "" }

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "creates_index", false) == true
  object.get(migration, "table_rows_known", false) != true
  msg := sprintf("migration %v creates an index on '%v' but fresh table-size evidence is unavailable", [migration.name, migration.table])
}
