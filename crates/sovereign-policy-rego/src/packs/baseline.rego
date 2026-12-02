package sovereign.baseline

import rego.v1

# Platform-wide non-negotiable guardrails. Missing evidence is not success.
deny contains msg if {
  input.kind == "deploy"
  image := object.get(input, "image", {})
  not object.get(image, "signature_verified", false)
  ref := object.get(image, "ref", "<unknown>")
  msg := sprintf("image %v has no verified cosign signature", [ref])
}

deny contains msg if {
  input.kind == "deploy"
  app := object.get(input, "app", {})
  object.get(app, "owner", "") == ""
  name := object.get(app, "name", "<unknown>")
  msg := sprintf("service %v has no owner declared", [name])
}

deny contains msg if {
  input.kind == "config_change"
  some resource in object.get(input, "resources", [])
  resource.type == "bucket"
  resource.acl == "public-read"
  msg := sprintf("bucket %v uses public-read access", [object.get(resource, "name", "<unknown>")])
}

warn contains msg if { false; msg := "" }
