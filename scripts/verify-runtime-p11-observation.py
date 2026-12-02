#!/usr/bin/env python3
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

def read(path):
    return (ROOT / path).read_text()

runtime = read("crates/sovereign-core/src/ports/runtime.rs")
ports = read("crates/sovereign-core/src/ports/mod.rs")
docker = read("crates/sovereign-runtime-docker/src/lib.rs")
report = read("docs/runtime/P11-validation-report.md")
plan = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
checks = [
    ("typed container lifecycle observation exists", "pub enum ContainerLifecycleState" in runtime),
    ("observation binds runtime ID/name/image/state", all(x in runtime for x in ["pub struct ContainerObservation", "pub id: String", "pub name: String", "pub image: String", "pub state: ContainerLifecycleState"])),
    ("observation preserves every host IP/port binding and owner labels", "pub struct HostPortBinding" in runtime and "pub host_port_bindings: BTreeMap<u16, Vec<HostPortBinding>>" in runtime and "pub labels: BTreeMap<String, String>" in runtime),
    ("Docker observation does not normalize missing host IP to loopback", "host_ip: binding.host_ip.clone().unwrap_or_default()" in docker and "let observed_bindings = bindings" in docker),
    ("ContainerSpec labels are backward compatible on deserialize", "#[serde(default)]\n    pub labels: BTreeMap<String, String>" in runtime),
    ("runtime inspection is an explicit optional operation", "async fn inspect_container(&self, _container_name: &str) -> Result<Option<ContainerObservation>, AppError>" in runtime),
    ("new runtime types are publicly re-exported", "ContainerLifecycleState, ContainerObservation" in ports),
    ("Docker inspection treats only HTTP 404 as absence", "status_code: 404" in docker and "}) => return Ok(None)" in docker),
    ("Docker inspection preserves all non-404 errors", "inspect_container({name}): {error}" in docker),
    ("Docker inspection requires exact returned name", "observed_name != name" in docker),
    ("Docker inspection reads managed labels", "value.labels.clone()" in docker),
    ("Docker creation forwards spec labels", "labels: if spec.labels.is_empty()" in docker),
    ("all deployment/preview/rollback specs initialize label policy", all("labels: std::collections::BTreeMap::new()" in read(p) for p in ["crates/sovereign-core/src/use_cases/deploy.rs", "crates/sovereign-core/src/use_cases/preview.rs", "crates/sovereign-core/src/use_cases/rollback.rs"])),
    ("runtime observation serde tests are authored", "container_observation_preserves_owner_labels_and_port_bindings" in runtime),
    ("completion program is present", plan.exists()),
    ("validation report records P11.24", "P11.24 Slice 20 — Identity-bound runtime observation substrate" in report),
]
for label, ok in checks:
    print(("PASS " if ok else "FAIL ") + label)
if not all(ok for _, ok in checks):
    raise SystemExit(1)
print(f"PASS {len(checks)} P11.24 runtime-observation source contracts")
