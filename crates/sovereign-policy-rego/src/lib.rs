//! In-process Rego policy evaluation for Sovereign.
//!
//! The evaluator intentionally ships without Regorus' HTTP, network, URL,
//! clock, UUID, YAML, or other optional builtin groups. Policies receive a
//! bounded JSON snapshot assembled by Sovereign; they cannot make network
//! requests or inspect the host themselves. All facts that affect an allow
//! decision must be supplied by a trusted platform adapter.

use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use regorus::utils::limits::{ExecutionTimerConfig, PolicyLengthConfig};
use regorus::{Engine, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const MAX_INPUT_BYTES: usize = 1_048_576;
const MAX_CUSTOM_PACK_BYTES: usize = 262_144;
const MAX_CUSTOM_PACKS: usize = 128;
const MAX_TOTAL_POLICY_BYTES: usize = 4 * 1024 * 1024;
const MAX_POLICY_EVALUATION: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyOutcome {
    Allow,
    Deny,
    Warn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub decision: PolicyOutcome,
    pub reasons: Vec<String>,
    pub input_sha256: String,
    pub policy_sha256: String,
    pub evaluated_packs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedCustomPack {
    pub id: String,
    pub package: String,
    pub source: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPackSource {
    pub id: String,
    pub package: String,
    pub source: String,
    pub sha256: String,
}

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("policy compilation or evaluation failed: {0}")]
    Regorus(String),
    #[error("policy input exceeds the {MAX_INPUT_BYTES}-byte limit")]
    InputTooLarge,
    #[error("custom policy pack exceeds the {MAX_CUSTOM_PACK_BYTES}-byte limit")]
    PackTooLarge,
    #[error("invalid policy pack ID `{0}`")]
    InvalidPackId(String),
    #[error("custom policy package must be exactly `data.sovereign.custom.{0}`")]
    InvalidPackage(String),
    #[error("policy output is not a string set: {0}")]
    InvalidResult(String),
}

#[derive(Clone, Copy)]
struct BuiltinPack {
    id: &'static str,
    package: &'static str,
    source: &'static str,
}

const BUILTINS: &[BuiltinPack] = &[
    BuiltinPack { id: "baseline", package: "data.sovereign.baseline", source: include_str!("packs/baseline.rego") },
    BuiltinPack { id: "cost", package: "data.sovereign.cost", source: include_str!("packs/cost.rego") },
    BuiltinPack { id: "compliance", package: "data.sovereign.compliance", source: include_str!("packs/compliance.rego") },
    BuiltinPack { id: "migrations.expand_contract_required", package: "data.sovereign.migrations.expand_contract_required", source: include_str!("packs/expand_contract_required.rego") },
    BuiltinPack { id: "migrations.lock_timeout_required", package: "data.sovereign.migrations.lock_timeout_required", source: include_str!("packs/lock_timeout_required.rego") },
    BuiltinPack { id: "migrations.large_table_alter_warn", package: "data.sovereign.migrations.large_table_alter_warn", source: include_str!("packs/large_table_alter_warn.rego") },
    BuiltinPack { id: "migrations.concurrent_index_required", package: "data.sovereign.migrations.concurrent_index_required", source: include_str!("packs/concurrent_index_required.rego") },
];

/// Metadata visible to `sovereign policy list` and `templates`.
pub fn builtin_packs() -> Vec<(&'static str, &'static str, bool)> {
    BUILTINS.iter().map(|p| {
        let is_template = p.id.starts_with("migrations.");
        (p.id, p.package, is_template)
    }).collect()
}

/// Return the fixed descriptions for the four migration-safety templates.
pub fn migration_templates() -> Vec<(&'static str, &'static str)> {
    vec![
        ("migrations.expand_contract_required", "Require expand/contract and backfill artifacts for destructive DDL across the next two release branches."),
        ("migrations.lock_timeout_required", "Require PostgreSQL lock_timeout in the application database pool."),
        ("migrations.large_table_alter_warn", "Warn before ALTER TABLE operations against tables with at least one million rows."),
        ("migrations.concurrent_index_required", "Require PostgreSQL CONCURRENTLY or MySQL INPLACE/LOCK=NONE for indexes on large tables."),
    ]
}

/// Validate and canonicalize an uploaded custom rule pack before persistence.
/// The package namespace is fixed so a pack cannot shadow Sovereign's builtins.
pub fn validate_custom_pack(id: &str, source: &str) -> Result<ValidatedCustomPack, PolicyError> {
    if !valid_custom_id(id) {
        return Err(PolicyError::InvalidPackId(id.to_owned()));
    }
    if source.len() > MAX_CUSTOM_PACK_BYTES {
        return Err(PolicyError::PackTooLarge);
    }
    let mut engine = configured_engine();
    let package = engine
        .add_policy(format!("custom-{id}.rego"), source.to_owned())
        .map_err(|e| PolicyError::Regorus(e.to_string()))?;
    let expected = format!("data.sovereign.custom.{id}");
    if package != expected {
        return Err(PolicyError::InvalidPackage(id.to_owned()));
    }
    // Requiring both partial-set rules means the policy cannot compile but
    // silently evade the evaluation contract.
    // Both entrypoints are part of the custom-pack contract. A pack that
    // has no warnings can declare an intentionally empty `warn` set.
    let _deny_entrypoint = engine.eval_rule(format!("{package}.deny"))
        .map_err(|e| PolicyError::Regorus(format!("custom pack must declare a deny set: {e}")))?;
    let _warn_entrypoint = engine.eval_rule(format!("{package}.warn"))
        .map_err(|e| PolicyError::Regorus(format!("custom pack must declare a warn set (it may be empty): {e}")))?;
    let digest = sha256(source.as_bytes());
    Ok(ValidatedCustomPack {
        id: format!("custom.{id}"),
        package,
        source: source.to_owned(),
        sha256: digest,
    })
}

/// Evaluate enabled built-in and custom packs against a bounded JSON input.
pub fn evaluate(
    input: &serde_json::Value,
    enabled_builtin_ids: &[String],
    custom_packs: &[CustomPackSource],
) -> Result<PolicyDecision, PolicyError> {
    let input_json = serde_json::to_string(input).map_err(|e| PolicyError::Regorus(e.to_string()))?;
    if input_json.len() > MAX_INPUT_BYTES {
        return Err(PolicyError::InputTooLarge);
    }

    if custom_packs.len() > MAX_CUSTOM_PACKS
        || custom_packs.iter().map(|pack| pack.source.len()).sum::<usize>() > MAX_TOTAL_POLICY_BYTES
    {
        return Err(PolicyError::PackTooLarge);
    }

    let mut engine = configured_engine();
    let mut pack_digests: Vec<(String, String)> = Vec::new();
    let mut evaluated_packs = Vec::new();

    for pack in BUILTINS {
        if !enabled_builtin_ids.iter().any(|id| id == pack.id) {
            continue;
        }
        let package = engine
            .add_policy(format!("{}.rego", pack.id.replace('.', "_")), pack.source.to_owned())
            .map_err(|e| PolicyError::Regorus(format!("{}: {e}", pack.id)))?;
        if package != pack.package {
            return Err(PolicyError::Regorus(format!("built-in pack {} declared unexpected package {}", pack.id, package)));
        }
        pack_digests.push((pack.id.to_owned(), sha256(pack.source.as_bytes())));
        evaluated_packs.push(pack.id.to_owned());
    }

    for pack in custom_packs {
        if pack.source.len() > MAX_CUSTOM_PACK_BYTES || !valid_custom_id(pack.id.strip_prefix("custom.").unwrap_or("")) {
            return Err(PolicyError::InvalidPackId(pack.id.clone()));
        }
        let expected_package = format!("data.sovereign.custom.{}", pack.id.trim_start_matches("custom."));
        let package = engine
            .add_policy(format!("{}.rego", pack.id.replace('.', "_")), pack.source.clone())
            .map_err(|e| PolicyError::Regorus(format!("{}: {e}", pack.id)))?;
        if package != expected_package || package != pack.package {
            return Err(PolicyError::InvalidPackage(pack.id.clone()));
        }
        let actual_digest = sha256(pack.source.as_bytes());
        if actual_digest != pack.sha256 {
            return Err(PolicyError::Regorus(format!("custom pack {} digest mismatch", pack.id)));
        }
        pack_digests.push((pack.id.clone(), actual_digest));
        evaluated_packs.push(pack.id.clone());
    }

    // No policy packs enabled is a configuration error, not an implicit allow.
    if evaluated_packs.is_empty() {
        return Err(PolicyError::Regorus("no enabled policy packs are available".into()));
    }

    engine.set_input(Value::from_json_str(&input_json).map_err(|e| PolicyError::Regorus(e.to_string()))?);
    let mut denies = Vec::new();
    let mut warns = Vec::new();
    for (id, package) in active_packages(enabled_builtin_ids, custom_packs) {
        let deny_path = format!("{package}.deny");
        let warn_path = format!("{package}.warn");
        denies.extend(evaluate_string_set(&mut engine, &deny_path).map_err(|e| PolicyError::Regorus(format!("{id}: {e}")))?);
        warns.extend(evaluate_string_set(&mut engine, &warn_path).map_err(|e| PolicyError::Regorus(format!("{id}: {e}")))?);
    }

    denies.sort();
    denies.dedup();
    warns.sort();
    warns.dedup();
    let (decision, reasons) = if !denies.is_empty() {
        (PolicyOutcome::Deny, denies)
    } else if !warns.is_empty() {
        (PolicyOutcome::Warn, warns)
    } else {
        (PolicyOutcome::Allow, Vec::new())
    };

    pack_digests.sort_by(|a, b| a.0.cmp(&b.0));
    let digest_material = pack_digests.iter().map(|(id, digest)| format!("{id}:{digest}\n")).collect::<String>();
    Ok(PolicyDecision {
        decision,
        reasons,
        input_sha256: sha256(input_json.as_bytes()),
        policy_sha256: sha256(digest_material.as_bytes()),
        evaluated_packs,
    })
}

fn configured_engine() -> Engine {
    let mut engine = Engine::new();
    engine.set_rego_v0(false);
    engine.set_policy_length_config(PolicyLengthConfig {
        max_col: NonZeroU32::new(2048).expect("nonzero"),
        max_file_bytes: NonZeroUsize::new(MAX_CUSTOM_PACK_BYTES).expect("nonzero"),
        max_lines: NonZeroUsize::new(10_000).expect("nonzero"),
    });
    engine.set_execution_timer_config(ExecutionTimerConfig {
        limit: MAX_POLICY_EVALUATION,
        check_interval: NonZeroU32::new(1).expect("nonzero"),
    });
    engine
}

fn active_packages<'a>(
    enabled_builtin_ids: &'a [String],
    custom_packs: &'a [CustomPackSource],
) -> Vec<(String, String)> {
    let mut result = Vec::new();
    for pack in BUILTINS {
        if enabled_builtin_ids.iter().any(|id| id == pack.id) {
            result.push((pack.id.to_owned(), pack.package.to_owned()));
        }
    }
    for pack in custom_packs {
        result.push((pack.id.clone(), pack.package.clone()));
    }
    result
}

fn evaluate_string_set(engine: &mut Engine, path: &str) -> Result<Vec<String>, String> {
    let value = engine.eval_rule(path.to_owned()).map_err(|e| e.to_string())?;
    if value == Value::Undefined {
        return Ok(Vec::new());
    }
    let json = value.to_json_str().map_err(|e| e.to_string())?;
    serde_json::from_str::<Vec<String>>(&json).map_err(|_| PolicyError::InvalidResult(path.to_owned()).to_string())
}

fn valid_custom_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !id.starts_with('_')
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all_builtins() -> Vec<String> {
        BUILTINS.iter().map(|p| p.id.to_string()).collect()
    }

    #[test]
    fn unsigned_production_image_is_denied() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "prod",
            "app": {"name":"api", "owner":"team:platform", "security":{"audit_log_enabled":true,"encryption_at_rest":true}},
            "image": {"ref":"registry.example/api:v1", "signature_verified":false}
        }), &all_builtins(), &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons.iter().any(|reason| reason.contains("cosign")));
    }

    #[test]
    fn production_requires_audit_and_encryption_evidence() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "prod",
            "app": {"name":"api", "owner":"team:platform", "security":{"audit_log_enabled":false,"encryption_at_rest":false}},
            "image": {"ref":"registry.example/api:v1", "signature_verified":true}
        }), &all_builtins(), &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert_eq!(decision.reasons.len(), 2);
    }

    #[test]
    fn development_without_security_evidence_does_not_trigger_prod_controls() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "dev",
            "app": {"name":"api", "owner":"team:platform", "security":{}},
            "image": {"ref":"registry.example/api:v1", "signature_verified":true}
        }), &all_builtins(), &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Allow);
    }


    #[test]
    fn postgres_without_lock_timeout_is_denied() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "staging",
            "app": {"name":"api", "owner":"team:platform", "db":{"engine":"postgres", "pool":{"lock_timeout":""}}},
            "image": {"ref":"registry.example/api@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "signature_verified":true}
        }), &["migrations.lock_timeout_required".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons[0].contains("lock_timeout"));
    }

    #[test]
    fn large_table_alter_is_warn_not_deny() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "staging",
            "app": {"name":"api", "owner":"team:platform", "migrations":[{"name":"0042_expand","table":"orders","alters_table":true,"table_rows":1_250_000}]}
        }), &["migrations.large_table_alter_warn".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Warn);
        assert!(decision.reasons[0].contains("pg_repack"));
    }

    #[test]
    fn large_postgres_index_requires_concurrently() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "staging",
            "app": {"name":"api", "owner":"team:platform", "db":{"engine":"postgres"}, "migrations":[{"name":"0103_idx_orders","table":"orders","creates_index":true,"table_rows":1_200_000,"concurrent":false}]}
        }), &["migrations.concurrent_index_required".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons[0].contains("CONCURRENTLY"));
    }

    #[test]
    fn production_cost_policy_requires_signed_evidence_facts() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "prod",
            "app": {"name": "api", "owner": "team:platform", "security": {"audit_log_enabled": true, "encryption_at_rest": true}},
            "image": {"ref": "registry.example/api@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "signature_verified": true},
            "cost": {"evidence_verified": false}
        }), &["baseline".to_string(), "cost".to_string(), "compliance".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons.iter().any(|reason| reason.contains("cost")));
    }

    #[test]
    fn signed_cost_facts_deny_overspend_and_unapproved_instance() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "staging",
            "app": {"name": "api", "owner": "team:platform"},
            "cost": {"evidence_verified": true, "observed_egress_bytes": 1100, "egress_budget_bytes": 1000,
                      "instance_type": "c3-large", "allowed_instance_types": ["c3-small"]}
        }), &["cost".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons.iter().any(|reason| reason.contains("exceeds budget")));
        assert!(decision.reasons.iter().any(|reason| reason.contains("not in the approved")));
    }

    #[test]
    fn destructive_migration_requires_both_expand_and_backfill_in_two_branches() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "staging",
            "app": {"name": "api", "owner": "team:platform", "db": {"engine": "postgres"},
                    "migrations": [{"name": "0042_drop_email", "destructive": true,
                                    "expand_file_present": true, "backfill_file_present": false}]},
            "release": {"inventory_complete": true, "next_branches": ["release/1.2.0", "release/1.3.0"]}
        }), &["migrations.expand_contract_required".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons.iter().any(|reason| reason.contains("backfill")));
    }

    #[test]
    fn missing_expand_contract_inventory_fails_closed_for_database_deploys() {
        let decision = evaluate(&json!({
            "kind": "deploy", "environment": "prod",
            "app": {"name":"api", "owner":"team:platform", "db":{"engine":"postgres"}},
            "release": {"inventory_complete":false, "next_branches":[]}
        }), &["migrations.expand_contract_required".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
    }

    #[test]
    fn public_read_bucket_change_is_denied() {
        let decision = evaluate(&json!({
            "kind": "config_change", "environment": "prod",
            "app": {"name": "api", "owner": "team:platform"},
            "resources": [{"type": "bucket", "name": "customer-data", "acl": "public-read"}]
        }), &["baseline".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Deny);
        assert!(decision.reasons.iter().any(|reason| reason.contains("public-read")));
    }

    #[test]
    fn private_bucket_change_is_allowed_by_baseline() {
        let decision = evaluate(&json!({
            "kind": "config_change", "environment": "prod",
            "app": {"name": "api", "owner": "team:platform"},
            "resources": [{"type": "bucket", "name": "customer-data", "acl": "private"}]
        }), &["baseline".to_string()], &[]).unwrap();
        assert_eq!(decision.decision, PolicyOutcome::Allow);
    }

    #[test]
    fn custom_pack_must_use_the_sovereign_custom_namespace() {
        let source = "package other\nimport rego.v1\ndeny contains msg if { msg := \"no\" }\nwarn contains msg if { false; msg := \"\" }\n";
        assert!(validate_custom_pack("acme", source).is_err());
        let valid = "package sovereign.custom.acme\nimport rego.v1\ndeny contains msg if { msg := \"no\" }\nwarn contains msg if { false; msg := \"\" }\n";
        assert!(validate_custom_pack("acme", valid).is_ok());
    }
}
