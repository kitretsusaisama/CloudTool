package sovereign.migrations.lock_timeout_required

import rego.v1

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  db := object.get(app, "db", {})
  object.get(db, "engine", "") == "postgres"
  pool := object.get(db, "pool", {})
  object.get(pool, "lock_timeout", "") == ""
  name := object.get(app, "name", "<unknown>")
  msg := sprintf("app '%v' has no lock_timeout configured; set database.pool.lock_timeout: 5s in app.yaml", [name])
}

warn contains msg if { false; msg := "" }
