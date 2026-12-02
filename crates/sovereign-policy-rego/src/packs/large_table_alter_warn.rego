package sovereign.migrations.large_table_alter_warn

import rego.v1

warn contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "alters_table", false) == true
  object.get(migration, "table_rows", 0) >= 1000000
  msg := sprintf("migration %v alters %v with %v rows; consider pg_repack or an online schema rewrite", [migration.name, migration.table, migration.table_rows])
}

deny contains msg if { false; msg := "" }

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  migrations := object.get(app, "migrations", [])
  some migration in migrations
  object.get(migration, "alters_table", false) == true
  object.get(migration, "table_rows_known", false) != true
  msg := sprintf("migration %v alters '%v' but fresh pg_stat_user_tables row-count evidence is unavailable", [migration.name, migration.table])
}
