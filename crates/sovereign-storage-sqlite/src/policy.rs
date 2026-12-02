//! Durable Rego policy-pack state and append-only evaluation evidence.
use sqlx::Sqlite;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use sovereign_core::error::AppError;
use sovereign_core::domain::Timestamp;

use crate::SqliteState;

const MAX_PACK_BYTES: usize = 262_144;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct PolicyPackRecord {
    pub pack_id: String,
    pub package: String,
    pub source: Option<String>,
    pub sha256: Option<String>,
    pub version: i64,
    pub enabled: bool,
    pub builtin: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CustomPolicyPackRecord {
    pub pack_id: String,
    pub package: String,
    pub source: String,
    pub sha256: String,
    pub version: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyEvaluationEvidence {
    pub app_id: Option<Vec<u8>>,
    pub app_name: Option<String>,
    pub environment: String,
    pub action: String,
    pub decision: String,
    pub reasons: Vec<String>,
    pub input_sha256: String,
    pub policy_sha256: String,
    pub evaluated_packs: Vec<String>,
    pub actor: String,
    /// True only when a WARN decision was explicitly allowed at deploy time.
    pub warn_override: bool,
}

impl SqliteState {
    /// List installed built-in and custom policy packs.
    pub async fn list_policy_packs(&self) -> Result<Vec<PolicyPackRecord>, AppError> {
        sqlx::query_as::<_, PolicyPackRecord>(
            "SELECT pack_id, package, source, sha256, version, enabled, builtin, created_at, updated_at, updated_by \
             FROM policy_pack ORDER BY builtin DESC, pack_id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list policy packs: {e}")))
    }

    /// Return the currently enabled builtin IDs.
    pub async fn enabled_builtin_policy_ids(&self) -> Result<Vec<String>, AppError> {
        sqlx::query_scalar::<_, String>("SELECT pack_id FROM policy_pack WHERE builtin=1 AND enabled=1 ORDER BY pack_id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("load builtin policy state: {e}")))
    }

    /// Return enabled custom sources only. Builtin sources are compiled into
    /// the binary and cannot be replaced by database content.
    pub async fn enabled_custom_policy_packs(&self) -> Result<Vec<CustomPolicyPackRecord>, AppError> {
        sqlx::query_as::<_, CustomPolicyPackRecord>(
            "SELECT pack_id, package, source, sha256, version FROM policy_pack \
             WHERE builtin=0 AND enabled=1 ORDER BY pack_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("load custom policy packs: {e}")))
    }

    /// Install or replace a validated custom policy pack. The source digest is
    /// recomputed here rather than trusting the evaluator's caller.
    pub async fn install_custom_policy_pack(
        &self,
        pack_id: &str,
        package: &str,
        source: &str,
        expected_sha256: &str,
        actor: &str,
    ) -> Result<(), AppError> {
        if source.is_empty() || source.len() > MAX_PACK_BYTES || actor.trim().is_empty() {
            return Err(AppError::Validation("policy source must be non-empty and at most 256 KiB; actor is required".into()));
        }
        let actual = hex::encode(Sha256::digest(source.as_bytes()));
        if actual != expected_sha256 {
            return Err(AppError::Validation("policy source digest mismatch".into()));
        }
        let slug = pack_id.strip_prefix("custom.").unwrap_or("");
        if slug.is_empty() || slug.len() > 48 || !slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
            return Err(AppError::Validation("custom policy ID must be custom.<lowercase_slug>".into()));
        }
        let expected_package = format!("data.sovereign.custom.{slug}");
        if package != expected_package {
            return Err(AppError::Validation("custom policy package is outside data.sovereign.custom.<id>".into()));
        }

        let now = Timestamp::now().as_secs();
        let mut tx = self.pool.begin().await.map_err(|e| AppError::Storage(format!("begin policy install: {e}")))?;
        sqlx::query(
            "INSERT INTO policy_pack (pack_id, package, source, sha256, version, enabled, builtin, created_at, updated_at, updated_by) \
             VALUES (?, ?, ?, ?, 1, 1, 0, ?, ?, ?) \
             ON CONFLICT(pack_id) DO UPDATE SET package=excluded.package, source=excluded.source, \
             sha256=excluded.sha256, version=policy_pack.version+1, enabled=1, updated_at=excluded.updated_at, updated_by=excluded.updated_by \
             WHERE policy_pack.builtin=0",
        )
        .bind(pack_id).bind(package).bind(source).bind(&actual).bind(now).bind(now).bind(actor)
        .execute(&mut *tx).await.map_err(|e| AppError::Storage(format!("persist policy pack: {e}")))?;
        let payload = serde_json::json!({"pack_id":pack_id,"package":package,"sha256":actual,"operation":"install_or_update"});
        append_policy_audit(&mut tx, actor, "policy.pack.install", Some(pack_id), &payload, None, now).await?;
        tx.commit().await.map_err(|e| AppError::Storage(format!("commit policy install: {e}")))?;
        Ok(())
    }

    /// Enable/disable a pack with an append-only audit event. The baseline
    /// pack cannot be disabled because doing so would remove the mandatory
    /// unsigned-image and owner guardrails.
    pub async fn set_policy_pack_enabled(&self, pack_id: &str, enabled: bool, actor: &str) -> Result<(), AppError> {
        if pack_id == "baseline" && !enabled {
            return Err(AppError::Validation("the baseline policy pack is mandatory and cannot be disabled".into()));
        }
        if actor.trim().is_empty() {
            return Err(AppError::Validation("policy change actor is required".into()));
        }
        let now = Timestamp::now().as_secs();
        let mut tx = self.pool.begin().await.map_err(|e| AppError::Storage(format!("begin policy state change: {e}")))?;
        let result = sqlx::query("UPDATE policy_pack SET enabled=?, updated_at=?, updated_by=? WHERE pack_id=?")
            .bind(enabled).bind(now).bind(actor).bind(pack_id)
            .execute(&mut *tx).await.map_err(|e| AppError::Storage(format!("update policy state: {e}")))?;
        if result.rows_affected() != 1 {
            return Err(AppError::Validation(format!("policy pack `{pack_id}` is not installed")));
        }
        let payload = serde_json::json!({"pack_id":pack_id,"enabled":enabled,"operation":if enabled {"enable"} else {"disable"}});
        append_policy_audit(&mut tx, actor, if enabled {"policy.pack.enable"} else {"policy.pack.disable"}, Some(pack_id), &payload, None, now).await?;
        tx.commit().await.map_err(|e| AppError::Storage(format!("commit policy state change: {e}")))?;
        Ok(())
    }

    /// Persist the policy result and its matching audit event atomically.
    /// Only hashes and decision metadata are stored; raw input may contain
    /// customer configuration and is deliberately not persisted.
    pub async fn record_policy_evaluation(&self, evidence: &PolicyEvaluationEvidence) -> Result<(), AppError> {
        if !["allow", "deny", "warn"].contains(&evidence.decision.as_str())
            || !["dev", "staging", "prod"].contains(&evidence.environment.as_str())
            || evidence.actor.trim().is_empty()
            || (evidence.warn_override && evidence.decision != "warn")
            || !is_sha256(&evidence.input_sha256)
            || !is_sha256(&evidence.policy_sha256)
        {
            return Err(AppError::Validation("invalid policy evaluation evidence".into()));
        }
        let id = Uuid::new_v4().to_string();
        let now = Timestamp::now().as_secs();
        let reasons = serde_json::to_string(&evidence.reasons).map_err(|e| AppError::internal(format!("encode policy reasons: {e}")))?;
        let packs = serde_json::to_string(&evidence.evaluated_packs).map_err(|e| AppError::internal(format!("encode policy packs: {e}")))?;
        let mut tx = self.pool.begin().await.map_err(|e| AppError::Storage(format!("begin policy evidence: {e}")))?;
        sqlx::query(
            "INSERT INTO policy_evaluation (id,app_id,app_name,environment,action,decision,reasons_json,input_sha256,policy_sha256,evaluated_packs_json,actor,evaluated_at,warn_override) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&id).bind(&evidence.app_id).bind(&evidence.app_name).bind(&evidence.environment)
        .bind(&evidence.action).bind(&evidence.decision).bind(&reasons).bind(&evidence.input_sha256)
        .bind(&evidence.policy_sha256).bind(&packs).bind(&evidence.actor).bind(now).bind(evidence.warn_override)
        .execute(&mut *tx).await.map_err(|e| AppError::Storage(format!("insert policy evaluation: {e}")))?;
        let payload = serde_json::json!({
            "evaluation_id":id,"app_name":evidence.app_name,"environment":evidence.environment,
            "action":evidence.action,"decision":evidence.decision,"reasons":evidence.reasons,
            "input_sha256":evidence.input_sha256,"policy_sha256":evidence.policy_sha256,
            "evaluated_packs":evidence.evaluated_packs,
            "warn_override":evidence.warn_override
        });
        let policy = serde_json::json!({"decision":evidence.decision,"reasons":evidence.reasons,"evaluation_id":id,"warn_override":evidence.warn_override});
        append_policy_audit(&mut tx, &evidence.actor, "policy.evaluate", evidence.app_name.as_deref(), &payload, Some(&policy), now).await?;
        tx.commit().await.map_err(|e| AppError::Storage(format!("commit policy evidence: {e}")))?;
        Ok(())
    }
}

async fn append_policy_audit(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    actor: &str,
    action: &str,
    target: Option<&str>,
    payload: &serde_json::Value,
    policy_decision: Option<&serde_json::Value>,
    now: i64,
) -> Result<(), AppError> {
    // audit_event has a coarse `kind` column; retain the exact policy action
    // inside the immutable payload so install/enable/disable/evaluate are
    // distinguishable when queried or exported.
    let mut audit_payload = payload.clone();
    match &mut audit_payload {
        serde_json::Value::Object(fields) => { fields.insert("audit_action".into(), serde_json::Value::String(action.to_owned())); }
        _ => { audit_payload = serde_json::json!({"audit_action":action,"details":payload}); }
    }
    let payload = serde_json::to_string(&audit_payload).map_err(|e| AppError::internal(format!("encode policy audit payload: {e}")))?;
    let policy = policy_decision.map(serde_json::to_string).transpose().map_err(|e| AppError::internal(format!("encode policy audit decision: {e}")))?;
    sqlx::query("INSERT INTO audit_event (ts,actor,kind,target,payload,policy_decision) VALUES (?,?, 'system', ?, ?, ?)")
        .bind(now).bind(actor).bind(target).bind(payload).bind(policy)
        .execute(&mut **tx).await.map_err(|e| AppError::Storage(format!("append policy audit event {action}: {e}")))?;
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migration_seeds_all_builtin_packs_and_baseline_cannot_be_disabled() {
        let state = SqliteState::open_in_memory().await.unwrap();
        let packs = state.list_policy_packs().await.unwrap();
        assert_eq!(packs.len(), 7);
        assert!(packs.iter().all(|pack| pack.enabled && pack.builtin));
        assert!(state.set_policy_pack_enabled("baseline", false, "test").await.is_err());
    }

    #[tokio::test]
    async fn custom_pack_install_is_audited_and_replay_updates_version() {
        let state = SqliteState::open_in_memory().await.unwrap();
        let source = "package sovereign.custom.example\nimport rego.v1\ndeny contains msg if { msg := \"denied\" }\n";
        let digest = hex::encode(Sha256::digest(source.as_bytes()));
        state.install_custom_policy_pack("custom.example", "data.sovereign.custom.example", source, &digest, "test").await.unwrap();
        let packs = state.list_policy_packs().await.unwrap();
        let pack = packs.iter().find(|pack| pack.pack_id == "custom.example").unwrap();
        assert_eq!(pack.version, 1);
        state.install_custom_policy_pack("custom.example", "data.sovereign.custom.example", source, &digest, "test").await.unwrap();
        let packs = state.list_policy_packs().await.unwrap();
        assert_eq!(packs.iter().find(|pack| pack.pack_id == "custom.example").unwrap().version, 2);
    }
}
