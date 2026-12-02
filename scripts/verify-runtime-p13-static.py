#!/usr/bin/env python3
"""P13 source-level verification; does not substitute for Rust compilation."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ALLOWED_LABELS = {
    "app", "class", "engine", "kind", "method", "mode", "outcome", "path",
    "phase", "protocol", "provider", "reason", "result", "state", "status",
    "step", "tool", "version",
}
FORBIDDEN_LABELS = {
    "job_id", "job", "app_id", "hostname", "host", "error", "err",
    "message", "ip", "token", "secret", "email", "url",
}
REQUIRED_METRICS = {
    "sovereign_build_info", "sovereign_ready", "sovereign_job_queue_depth",
    "sovereign_job_in_flight", "sovereign_job_oldest_queued_seconds",
    "sovereign_job_settled_total", "sovereign_schedule_lag_seconds",
    "sovereign_outbox_pending", "sovereign_outbox_dead", "sovereign_fleet_servers",
    "sovereign_cert_expiry_seconds", "sovereign_route_generation_drift",
}
EXPECTED_BENCHES = {
    "state_transitions", "cli_cold_start", "engine_idle_tick", "engine_dispatch_100",
    "engine_dispatch_1000", "reconcile_derive_1", "reconcile_derive_1000",
}


def macro_calls(source: str):
    pattern = re.compile(r"metrics::(counter|gauge|histogram)!\s*\(")
    for match in pattern.finditer(source):
        start = match.end()
        depth = 1
        i = start
        in_string = False
        escaped = False
        while i < len(source) and depth:
            char = source[i]
            if in_string:
                if escaped:
                    escaped = False
                elif char == "\\":
                    escaped = True
                elif char == '"':
                    in_string = False
            else:
                if char == '"':
                    in_string = True
                elif char == '(':
                    depth += 1
                elif char == ')':
                    depth -= 1
            i += 1
        yield match.group(1), source[start:i - 1], source.count("\n", 0, match.start()) + 1


def fail(errors: list[str], condition: bool, message: str):
    if not condition:
        errors.append(message)


def main() -> int:
    errors: list[str] = []
    metric_names: set[str] = set()
    macro_count = 0
    for path in (ROOT / "crates").rglob("*.rs"):
        if "target" in path.parts:
            continue
        content = path.read_text(encoding="utf-8", errors="replace")
        for _kind, body, line in macro_calls(content):
            macro_count += 1
            name_match = re.match(r"\s*\"([^\"]+)\"", body)
            if not name_match:
                errors.append(f"{path.relative_to(ROOT)}:{line}: metric name is not a string literal")
                continue
            name = name_match.group(1)
            metric_names.add(name)
            for label_match in re.finditer(r"\"([^\"]+)\"\s*=>", body):
                label = label_match.group(1)
                if label not in ALLOWED_LABELS:
                    errors.append(f"{path.relative_to(ROOT)}:{line}: label {label!r} is not allowlisted")
                if label in FORBIDDEN_LABELS:
                    errors.append(f"{path.relative_to(ROOT)}:{line}: forbidden high-cardinality label {label!r}")

    fail(errors, macro_count > 0, "no metrics macro call sites found")
    fail(errors, REQUIRED_METRICS <= metric_names,
         f"missing operational metric call sites: {sorted(REQUIRED_METRICS - metric_names)}")
    metrics_registry_source = (ROOT / "crates/sovereign-core/src/use_cases/metrics.rs").read_text()
    registry_match = re.search(r"pub const KNOWN_METRICS: &\[&str\] = &\[(.*?)\];", metrics_registry_source, re.S)
    known_metrics = set(re.findall(r'"([^"]+)"', registry_match.group(1))) if registry_match else set()
    test_metrics = {"sovereign_metrics_probe_total", "sovereign_test_metric_total"}
    fail(errors, bool(registry_match), "closed metric-name registry is missing")
    fail(errors, metric_names <= known_metrics | test_metrics,
         f"emitted metric names absent from the closed registry: {sorted(metric_names - known_metrics - test_metrics)}")

    daemon = (ROOT / "crates/sovereign/src/daemon.rs").read_text()
    fail(errors, '"/readyz"' in daemon and 'route("/health"' in daemon,
         "liveness/readiness routes are not both registered")
    fail(errors, "refresh_operational_metrics(&state).await" in daemon,
         "metrics endpoint does not refresh operational metrics from stores")
    fail(errors, '"sovereign_build_info"' in daemon and '"sovereign_daemon_up"' in daemon,
         "build-info / daemon-up gauges are missing")
    fail(errors, 'metrics::gauge!(\n        "sovereign_daemon_up",\n        "version"' not in daemon,
         "sovereign_daemon_up still has a version label")

    storage_jobs = (ROOT / "crates/sovereign-storage-sqlite/src/jobs.rs").read_text()
    storage_outbox = (ROOT / "crates/sovereign-storage-sqlite/src/outbox.rs").read_text()
    fail(errors, "async fn metrics_for_kind" in storage_jobs and "GROUP BY state" in storage_jobs,
         "job metrics must be aggregated in one grouped SQLite query")
    fail(errors, "count_dead" in storage_outbox and "state = 'dead'" in storage_outbox,
         "dead outbox aggregate is missing")

    orchestrator = (ROOT / "crates/sovereign-core/src/use_cases/orchestrator.rs").read_text()
    fail(errors, "bounded_job_kind_label" in orchestrator and '"unregistered"' in orchestrator
         and "self.registry.contains_key(&job.kind)" in orchestrator,
         "terminal job metrics can expose arbitrary persisted job-kind labels")

    release = (ROOT / "crates/sovereign-core/src/ports/update.rs").read_text()
    updater = (ROOT / "crates/sovereign/src/commands_update.rs").read_text()
    fail(errors, "pub fn supports_protocol" in release and "self.min_protocol <= protocol" in release,
         "release protocol compatibility range helper is missing")
    fail(errors, "latest.supports_protocol(sovereign_core::domain::PROTOCOL_VERSION)" in updater,
         "update check/apply does not use protocol compatibility ranges")
    fail(errors, "min_protocol: u32" in updater,
         "update check JSON does not expose min_protocol")

    baselines = json.loads((ROOT / "benchmarks/baselines.json").read_text())
    actual_benches = set(baselines) - {"_meta"}
    fail(errors, actual_benches == EXPECTED_BENCHES,
         f"benchmark baseline keys mismatch; missing={sorted(EXPECTED_BENCHES-actual_benches)}, extra={sorted(actual_benches-EXPECTED_BENCHES)}")
    for name in EXPECTED_BENCHES & actual_benches:
        row = baselines[name]
        fail(errors, isinstance(row.get("budget_ns"), int) and row["budget_ns"] > 0,
             f"benchmark {name} has no positive absolute budget")
        fail(errors, row.get("recorded_ns") is None or isinstance(row.get("recorded_ns"), int),
             f"benchmark {name} recorded_ns is neither a measured integer nor null")
        fail(errors, row.get("commit") is None or bool(re.fullmatch(r"[0-9a-fA-F]{40}", str(row.get("commit")))),
             f"benchmark {name} commit is not a full git hash or null")

    for path in [ROOT / "scripts/bench-check.py", ROOT / "scripts/bench-record.py", ROOT / "scripts/bench-record.sh"]:
        fail(errors, path.exists(), f"missing benchmark gate component: {path.relative_to(ROOT)}")
    soak = (ROOT / "scripts/soak.sh").read_text()
    fail(errors, "set -Eeuo pipefail" in soak, "soak script must fail on unhandled errors")
    fail(errors, "SOAK_CONFIRM_DISPOSABLE_HOST" in soak and "SOAK_SCENARIO_DRIVER" in soak,
         "soak script lacks destructive-host consent or a real scenario driver requirement")
    fail(errors, "lease_expires_at" in soak and "heartbeat_at" not in soak,
         "soak SQL uses the wrong job lease column")
    fail(errors, "Authorization: Bearer $METRICS_TOKEN" in soak,
         "soak metrics scrape is not authenticated")
    fail(errors, "SOAK_APP_URL" in soak and "check_app_health" in soak
         and "PREVIOUS_APP_HEALTH" in soak,
         "soak does not monitor the disposable app through its routed health URL")
    for required_metric in REQUIRED_METRICS:
        fail(errors, required_metric in soak,
             f"soak does not require operational metric family {required_metric}")
    fail(errors, "collect_journal_warnings" in soak and "journalctl" in soak,
         "soak evidence does not collect systemd journal warnings")
    fail(errors, "|| true" not in soak,
         "soak script suppresses command failures")
    fail(errors, soak.count('PREVIOUS_READY="unknown"') >= 3,
         "soak must invalidate cached readiness before checking daemon/runtime recovery")
    driver_path = ROOT / "crates/sovereign/src/bin/sovereign-soak-driver.rs"
    driver = driver_path.read_text() if driver_path.exists() else ""
    fail(errors, bool(driver), "repository-owned P13 soak scenario driver is missing")
    fail(errors, "SqliteState::open_existing" in driver and "JobState::Succeeded" in driver,
         "soak scenario driver must use the non-migrating database opener and await durable job success")
    fail(errors, 'app.env != AppEnv::Dev' in driver and 'app.name.starts_with("soak-")' in driver,
         "soak driver must restrict deployment to explicitly named disposable dev apps")
    fail(errors, "job_kind::DEPLOY" in driver and "job_kind::RETENTION_PRUNE" in driver
         and "request_cancel" in driver and "first.id != duplicate.id" in driver,
         "soak driver does not exercise duplicate deploy, cancellation, and real retention")
    storage = (ROOT / "crates/sovereign-storage-sqlite/src/lib.rs").read_text()
    fail(errors, "pub async fn open_existing" in storage and "create_if_missing(false)" in storage
         and "max_live_jobs: configured_max_live_jobs()?" in storage,
         "non-migrating open-existing storage constructor is missing or does not initialize bounded queue policy")
    fail(errors, (ROOT / "crates/sovereign-storage-sqlite/tests/open_existing.rs").exists(),
         "non-migrating database opener has no regression test")
    soak_workflow = (ROOT / ".github/workflows/soak.yml").read_text()
    fail(errors, "cargo build --locked --release -p sovereign --bin sovereign-soak-driver" in soak_workflow,
         "soak workflow does not build the repository-owned driver")
    fail(errors, "SOVEREIGN_SOAK_SCENARIO_DRIVER" not in soak_workflow,
         "soak workflow still depends on an external scenario-driver variable")
    fail(errors, (ROOT / ".github/workflows/ci.yml").exists(), "CI workflow missing")
    fail(errors, (ROOT / ".github/workflows/soak.yml").exists(), "dedicated-host soak workflow missing")
    evidence = (ROOT / "docs/release-evidence.md").read_text()
    fail(errors, "NOT RUN" in evidence and "24 hours" not in evidence,
         "release evidence template still claims an unexecuted soak passed")
    for name in EXPECTED_BENCHES:
        expected_budget = f"{baselines[name]['budget_ns']:,}"
        matching_lines = [line for line in evidence.splitlines() if f"`{name}`" in line]
        fail(errors, bool(matching_lines) and expected_budget in matching_lines[0],
             f"release evidence budget for {name} differs from benchmarks/baselines.json")

    if errors:
        print("P13 STATIC VERIFICATION FAILED")
        for error in errors:
            print(f" - {error}")
        return 1
    print(f"P13 STATIC VERIFICATION PASSED: {macro_count} metric macro call sites; {len(REQUIRED_METRICS)} required operational metrics; {len(EXPECTED_BENCHES)} benchmark gates; safe soak and release evidence checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
