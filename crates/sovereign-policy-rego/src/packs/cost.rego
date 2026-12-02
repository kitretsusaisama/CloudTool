package sovereign.cost

import rego.v1

# Budgets are facts supplied by the trusted inventory/metrics adapter.
# If an observation is absent this rule does not fabricate one; production
# deployment is still subject to the baseline/compliance packs.
deny contains msg if {
  input.kind == "deploy"
  cost := object.get(input, "cost", {})
  budget := object.get(cost, "egress_budget_bytes", -1)
  observed := object.get(cost, "observed_egress_bytes", -1)
  budget >= 0
  observed >= 0
  observed > budget
  msg := sprintf("egress usage %v bytes exceeds budget %v bytes", [observed, budget])
}

deny contains msg if {
  input.kind == "deploy"
  cost := object.get(input, "cost", {})
  allowed := object.get(cost, "allowed_instance_types", [])
  count(allowed) > 0
  instance := object.get(cost, "instance_type", "")
  not (instance in allowed)
  msg := sprintf("instance type %v is not in the approved instance type set", [instance])
}

warn contains msg if {
  input.kind == "deploy"
  cost := object.get(input, "cost", {})
  budget := object.get(cost, "egress_budget_bytes", -1)
  observed := object.get(cost, "observed_egress_bytes", -1)
  budget > 0
  observed >= 0
  observed * 100 >= budget * 80
  observed <= budget
  msg := sprintf("egress usage is at least 80%% of the configured budget (%v/%v bytes)", [observed, budget])
}

# Production cost limits are evidence-backed, not inferred from app.yaml.
deny contains msg if {
  input.kind == "deploy"
  input.environment == "prod"
  cost := object.get(input, "cost", {})
  object.get(cost, "evidence_verified", false) != true
  msg := "trusted production egress and instance inventory evidence is missing or expired"
}
