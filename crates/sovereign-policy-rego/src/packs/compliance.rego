package sovereign.compliance

import rego.v1

deny contains msg if {
  input.kind == "deploy"
  input.environment == "prod"
  app := object.get(input, "app", {})
  security := object.get(app, "security", {})
  not object.get(security, "audit_log_enabled", false)
  msg := "production deployment requires audit logging to be enabled and evidenced"
}

deny contains msg if {
  input.kind == "deploy"
  input.environment == "prod"
  app := object.get(input, "app", {})
  security := object.get(app, "security", {})
  not object.get(security, "encryption_at_rest", false)
  msg := "production deployment requires encryption at rest to be enabled and evidenced"
}

warn contains msg if { false; msg := "" }
